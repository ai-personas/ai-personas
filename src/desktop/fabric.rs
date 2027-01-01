//! Unified Persona Studio Subscription & Workcell Fabric state machine (`src/desktop/fabric.rs`).

use crate::desktop::{design, theme};
use ai_personas::colab_cli::accelerators::ColabAuthMode;
use ai_personas::colab_cli::cli_bridge::probe_auth;
use ai_personas::colab_cli::runtime::load_live_colab_state;
use ai_personas::fabric::{
    discover_and_enroll_logged_in_subscriptions, BrowserBudgetPreset, BrowserPlanTier,
    ConstitutionalRole, DiscoveredSubscriptionsReport, EnrolledPool, FabricRegistry,
    PersonaRoutingPolicy, PoolHealthState, PoolSurfaceKind, QuotaPoolId, QuotaWindow,
    RoutingStrategy, SurfaceSafetyEnvelope, SurfaceSafetySnapshot,
};
use ai_personas::local_llm::runtime::load_live_server_state;
use ai_personas::neural::homeostasis::{list_proposals, EvolutionProposal};
use ai_personas::neural::mcp_gateway::{
    any_browser_bridge_status, browser_bridge_generation, browser_bridge_status,
    clear_browser_circuit_breaker, ensure_workspace_mcp_gateway,
    is_routine_signin_breaker_reason, probe_chrome_cdp_version, probe_workspace_mcp_gateway,
    BrowserAcpSessionInfo, BrowserBridgeStatus, EXPECTED_BROWSER_EXTENSION_VERSION,
};
use ai_personas::neural::store::Store;
use ai_personas::neural::tunnel_manager::{detect_tunnel_backends, TunnelAvailability};
use ai_personas::neural::web_handoff::{
    format_atomic_prompt_with_mode, launch_acp_ready_chrome, open_chrome_extensions_page,
    resolve_browser_acp_extension_dir, warm_or_launch_system_browser, AtomicTicketSeed,
    BrowserLaunchOutcome, SurfaceTarget,
};
use ai_personas::neural::workcell::{
    detect_live_chrome_cdp_url, list_tasks_and_consultations,
    resolve_browser_acp_bridge_script_public,
};
use ai_personas::protocol::acp::{
    build_loopback_mcp_config, get_or_probe_acp_models, probe_antigravity_usage_zero_token,
    scan_installed_acp_agents, workcell_surface_label, AcpAgentDescriptor, AcpSessionModels,
    AcpTransport,
};
use eframe::egui::{self, Color32, RichText};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const DEFAULT_MCP_GATEWAY_PORT: u16 = 18090;
const MAX_GATEWAY_RECOVERY_RETRIES: u8 = 3;
const TASK_OBJECT_META_CACHE_CAP: usize = 512;

static FABRIC_PREF_TX: OnceLock<Sender<Box<dyn FnOnce() + Send>>> = OnceLock::new();
static FABRIC_PREF_INIT: Mutex<()> = Mutex::new(());

/// Execute a `fabric.sqlite` preference write on a single dedicated FIFO worker
/// thread so rapid checkbox/dropdown toggles always persist in exact UI order.
fn enqueue_fabric_pref_write(job: impl FnOnce() + Send + 'static) {
    let tx = if let Some(tx) = FABRIC_PREF_TX.get() {
        Some(tx)
    } else {
        let _guard = FABRIC_PREF_INIT
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(tx) = FABRIC_PREF_TX.get() {
            Some(tx)
        } else {
            let (tx, rx) = mpsc::channel::<Box<dyn FnOnce() + Send>>();
            if std::thread::Builder::new()
                .name("studio-fabric-prefs".into())
                .spawn(move || {
                    while let Ok(task) = rx.recv() {
                        task();
                    }
                })
                .is_ok()
            {
                let _ = FABRIC_PREF_TX.set(tx);
                FABRIC_PREF_TX.get()
            } else {
                None
            }
        }
    };
    if let Some(tx) = tx {
        let _ = tx.send(Box::new(job));
    } else {
        let _ = std::thread::spawn(job);
    }
}

/// RAII guard that always clears a lane's probing atomic flag on completion OR
/// thread panic, and optionally wakes the UI context.
struct ProbeFlagGuard {
    flag: Arc<AtomicBool>,
    wake: Option<egui::Context>,
}

impl ProbeFlagGuard {
    fn new(flag: Arc<AtomicBool>, wake: Option<egui::Context>) -> Self {
        Self { flag, wake }
    }

    fn suppress_wake(&mut self) {
        self.wake = None;
    }
}

impl Drop for ProbeFlagGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::Release);
        if let Some(ctx) = &self.wake {
            design::request_data_repaint(ctx);
        }
    }
}

/// Canonical preference slugs for built-in ACP delegated workcell surfaces.
/// NOTE: Codex ACP is strictly `"codex_acp"` (never `"codex"` or `"chatgpt_codex_responses"`)
/// so toggling ACP workcells never disables ChatGPT/Codex DirectWire.
const BUILTIN_ACP_PREF_SLUGS: &[&str] = &[
    "antigravity",
    "gemini_cli",
    "opencode",
    "claude_subscription",
    "codex_acp",
];

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct GoogleAiSubLanes {
    pub colab_compute_units: bool,
    pub gemini_api_credits: bool,
    pub antigravity_acp: bool,
    pub gemini_tasks_connected_app: bool,
}

impl GoogleAiSubLanes {
    pub fn from_pools(pools: &[EnrolledPool]) -> Self {
        let mut lanes = Self::default();
        for p in pools {
            if !p.enabled {
                continue;
            }
            match p.surface.as_str() {
                "colab_cu" => lanes.colab_compute_units = true,
                "gemini_api_credits" => lanes.gemini_api_credits = true,
                "antigravity" => lanes.antigravity_acp = true,
                "gemini_web_tasks"
                | "gemini_web_chat"
                | "gemini_web_notebook"
                | "gemini_web_agent" => lanes.gemini_tasks_connected_app = true,
                _ => {}
            }
        }
        lanes
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ColabProbeStatus {
    pub active: bool,
    pub session_name: Option<String>,
    pub endpoint_base: Option<String>,
    pub model_id: Option<String>,
    pub accelerator: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct LocalLlmProbeStatus {
    pub active: bool,
    pub endpoint_base: Option<String>,
    pub model_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DetectedCreditKey {
    pub env_var: String,
    pub vendor: String,
    pub present: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DelegatedTaskRow {
    pub task_id: String,
    pub work: String,
    pub actor: String,
    pub surface: String,
    #[serde(default)]
    pub execution_surface: Option<String>,
    #[serde(default)]
    pub execution_transport: Option<String>,
    #[serde(default)]
    pub failover_reason: Option<String>,
    pub status: String,
    pub brief: Option<String>,
    pub updated: i64,
    #[serde(default)]
    pub lease_expires_at: i64,
    #[serde(default)]
    pub effective_model: Option<String>,
    #[serde(default)]
    pub effective_model_name: Option<String>,
}

impl DelegatedTaskRow {
    pub fn effective_execution_surface(&self) -> &str {
        self.execution_surface
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.surface.as_str())
    }

    pub fn did_failover(&self) -> bool {
        if self
            .execution_transport
            .as_deref()
            .map(str::trim)
            .is_some_and(|t| t.eq_ignore_ascii_case("cli_acp_failover"))
        {
            return true;
        }
        self.execution_surface
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some_and(|exec| !exec.eq_ignore_ascii_case(self.surface.trim()))
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct BrowserBridgeSnapshot {
    pub extension: BrowserBridgeStatus,
    pub cdp_url: Option<String>,
    pub cdp_browser: Option<String>,
    pub cdp_script_ready: bool,
    pub extension_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct DelegatedConsultationRow {
    pub consultation_id: String,
    pub task_id: String,
    pub work: String,
    pub target_actor: String,
    pub status: String,
    pub question: Option<String>,
    pub reply: Option<String>,
    pub expires_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EntitlementProbeSummary {
    pub colab: ColabProbeStatus,
    pub google_oauth_email: Option<String>,
    pub google_oauth_signed_in: bool,
    pub local_llm: LocalLlmProbeStatus,
    pub acp_agents: Vec<AcpAgentDescriptor>,
    pub agy_remaining_fraction: Option<f64>,
    pub detected_credit_keys: Vec<DetectedCreditKey>,
    pub tunnel: TunnelAvailability,
    pub mcp_gateway_url: String,
    pub workcell_companion_url: String,
    pub mcp_pairing_snippet: String,
    pub discovery_report: DiscoveredSubscriptionsReport,
    pub probed_unix: u64,
}

pub struct FabricRefreshedPayload {
    pub pools: Vec<EnrolledPool>,
    pub quota_windows: Vec<QuotaWindow>,
    pub surface_safety: BTreeMap<String, SurfaceSafetySnapshot>,
    pub entitlements: EntitlementProbeSummary,
    pub acp_probes: BTreeMap<String, AcpSessionModels>,
    pub surface_enabled: BTreeMap<String, bool>,
    pub surface_models: BTreeMap<String, String>,
    pub routing_strategy: RoutingStrategy,
    pub browser_budget_preset: BrowserBudgetPreset,
    pub detected_browser_plan: Option<BrowserPlanTier>,
    pub delegated_tasks: Vec<DelegatedTaskRow>,
    pub delegated_consultations: Vec<DelegatedConsultationRow>,
    pub evolution_proposals: Vec<EvolutionProposal>,
    pub mcp_gateway: Option<(u16, String)>,
    pub pref_gen: u64,
}

pub enum FabricProbeEvent {
    Refreshed(Box<FabricRefreshedPayload>),
    PortfolioSettingsUpdated {
        routing_strategy: RoutingStrategy,
        browser_budget_preset: BrowserBudgetPreset,
        detected_browser_plan: Option<BrowserPlanTier>,
        surface_safety: Option<BTreeMap<String, SurfaceSafetySnapshot>>,
        pref_gen: u64,
    },
    AcpModelsProbed {
        acp_probes: BTreeMap<String, AcpSessionModels>,
        pools: Option<Vec<EnrolledPool>>,
        quota_windows: Option<Vec<QuotaWindow>>,
        surface_safety: Option<BTreeMap<String, SurfaceSafetySnapshot>>,
        surface_enabled: Option<BTreeMap<String, bool>>,
        surface_models: Option<BTreeMap<String, String>>,
        pref_gen: u64,
    },
    WorkcellRefreshed {
        delegated_tasks: Vec<DelegatedTaskRow>,
        delegated_consultations: Vec<DelegatedConsultationRow>,
        evolution_proposals: Vec<EvolutionProposal>,
        quota_windows: Option<Vec<QuotaWindow>>,
        surface_safety: Option<BTreeMap<String, SurfaceSafetySnapshot>>,
        mcp_gateway: Option<(bool, Option<(u16, String)>)>,
    },
    BridgeStatusUpdated {
        snapshot: Box<BrowserBridgeSnapshot>,
        mcp_gateway_live: Option<bool>,
        mcp_gateway: Option<(u16, String)>,
    },
    WarmBrowserOutcome(BrowserLaunchOutcome),
    ProbeError(String),
}

pub struct StudioFabricState {
    pub workspace_root: Option<PathBuf>,
    pub pools: Vec<EnrolledPool>,
    pub quota_windows: Vec<QuotaWindow>,
    pub surface_safety: BTreeMap<String, ai_personas::fabric::SurfaceSafetySnapshot>,
    pub google_lanes: GoogleAiSubLanes,
    pub persona_policies: BTreeMap<String, PersonaRoutingPolicy>,
    pub entitlements: Option<EntitlementProbeSummary>,
    pub acp_probes: BTreeMap<String, AcpSessionModels>,
    pub delegated_tasks: Vec<DelegatedTaskRow>,
    pub delegated_consultations: Vec<DelegatedConsultationRow>,
    pub bridge: BrowserBridgeSnapshot,
    pub mcp_gateway_port: u16,
    pub mcp_gateway_live: bool,
    pub mcp_lease_token: String,
    pub confidential_workspace: bool,
    pub routing_strategy: RoutingStrategy,
    pub browser_budget_preset: BrowserBudgetPreset,
    pub detected_browser_plan: Option<BrowserPlanTier>,
    pub pending_proposals: Vec<EvolutionProposal>,
    pub pending_forge_proposals: usize,
    pub last_ticket_seed: Option<AtomicTicketSeed>,
    pub last_browser_outcome: Option<BrowserLaunchOutcome>,
    pub last_error: Option<String>,
    pub probing: bool,
    pub probing_acp: bool,
    pub workcell_probing: bool,
    bridge_probing: bool,
    probing_flag: Arc<AtomicBool>,
    probing_acp_flag: Arc<AtomicBool>,
    workcell_probing_flag: Arc<AtomicBool>,
    bridge_probing_flag: Arc<AtomicBool>,
    repaint_ctx: Option<egui::Context>,
    bridge_last_polled: Option<Instant>,
    bridge_last_generation: u64,
    gateway_last_checked: Option<Instant>,
    gateway_recovery_failures: u8,
    browser_launch_until: Option<Instant>,
    workcell_refresh_queued: bool,
    local_pref_generation: u64,
    gemini_enabled_override: Option<bool>,
    acp_enabled_overrides: BTreeMap<String, bool>,
    acp_model_overrides: BTreeMap<String, Option<String>>,
    tx: Sender<FabricProbeEvent>,
    rx: Receiver<FabricProbeEvent>,
}

/// Alias exported for callers referencing the fabric UI state handle.
pub type FabricUiState = StudioFabricState;

impl Default for StudioFabricState {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            workspace_root: None,
            pools: Vec::new(),
            quota_windows: Vec::new(),
            surface_safety: BTreeMap::new(),
            google_lanes: GoogleAiSubLanes::default(),
            persona_policies: BTreeMap::new(),
            entitlements: None,
            acp_probes: BTreeMap::new(),
            delegated_tasks: Vec::new(),
            delegated_consultations: Vec::new(),
            bridge: BrowserBridgeSnapshot::default(),
            mcp_gateway_port: DEFAULT_MCP_GATEWAY_PORT,
            mcp_gateway_live: false,
            mcp_lease_token: "<lease-token>".to_owned(),
            confidential_workspace: false,
            routing_strategy: RoutingStrategy::default(),
            browser_budget_preset: BrowserBudgetPreset::default(),
            detected_browser_plan: None,
            pending_proposals: Vec::new(),
            pending_forge_proposals: 0,
            last_ticket_seed: None,
            last_browser_outcome: None,
            last_error: None,
            probing: false,
            probing_acp: false,
            workcell_probing: false,
            bridge_probing: false,
            probing_flag: Arc::new(AtomicBool::new(false)),
            probing_acp_flag: Arc::new(AtomicBool::new(false)),
            workcell_probing_flag: Arc::new(AtomicBool::new(false)),
            bridge_probing_flag: Arc::new(AtomicBool::new(false)),
            repaint_ctx: None,
            bridge_last_polled: None,
            bridge_last_generation: 0,
            gateway_last_checked: None,
            gateway_recovery_failures: 0,
            browser_launch_until: None,
            workcell_refresh_queued: false,
            local_pref_generation: 0,
            gemini_enabled_override: None,
            acp_enabled_overrides: BTreeMap::new(),
            acp_model_overrides: BTreeMap::new(),
            tx,
            rx,
        }
    }
}

impl StudioFabricState {
    pub fn bind_repaint_ctx(&mut self, ctx: &egui::Context) {
        if self.repaint_ctx.is_none() {
            self.repaint_ctx = Some(ctx.clone());
        }
    }
    pub fn set_workspace_root(&mut self, root: PathBuf) {
        if self.workspace_root.as_ref() != Some(&root) {
            self.gateway_recovery_failures = 0;
            self.bridge_last_polled = None;
        }
        self.workspace_root = Some(root);
    }

    pub fn set_mcp_gateway(&mut self, port: u16, lease_token: impl Into<String>) {
        self.mcp_gateway_port = port;
        self.mcp_lease_token = lease_token.into();
    }

    pub fn set_mcp_gateway_live(&mut self, live: bool) {
        self.mcp_gateway_live = live;
        if live {
            self.gateway_recovery_failures = 0;
        }
    }

    pub fn set_confidential_workspace(&mut self, enabled: bool) {
        self.confidential_workspace = enabled;
    }

    pub fn set_evolution_proposals(&mut self, proposals: Vec<EvolutionProposal>) {
        self.pending_forge_proposals = proposals.len();
        self.pending_proposals = proposals;
    }

    pub fn seed_atomic_ticket(
        &mut self,
        task_id: &str,
        actor: &str,
        surface: SurfaceTarget,
        fallback_brief: &str,
    ) -> Result<AtomicTicketSeed, String> {
        let seed = AtomicTicketSeed::build(task_id, actor, surface, fallback_brief)?;
        self.last_ticket_seed = Some(seed.clone());
        Ok(seed)
    }

    pub fn launch_warm_browser_async(&mut self, surface: SurfaceTarget) {
        self.browser_launch_until = Some(Instant::now() + Duration::from_secs(8));
        let tx = self.tx.clone();
        let wake = self.repaint_ctx.clone();
        let port = self.mcp_gateway_port;
        std::thread::spawn(move || {
            let url = if surface.is_gemini() {
                surface.build_acp_launch_url(None, Some(surface.default_mode()), Some(port), None)
            } else {
                surface.url().to_owned()
            };
            match warm_or_launch_system_browser(&url) {
                Ok(outcome) => {
                    let _ = tx.send(FabricProbeEvent::WarmBrowserOutcome(outcome));
                }
                Err(err) => {
                    let _ = tx.send(FabricProbeEvent::ProbeError(err));
                }
            }
            if let Some(ctx) = &wake {
                design::request_data_repaint(ctx);
            }
        });
    }

    pub fn launch_acp_chrome_async(&mut self) {
        self.browser_launch_until = Some(Instant::now() + Duration::from_secs(8));
        let tx = self.tx.clone();
        let wake = self.repaint_ctx.clone();
        let workspace_root = self.workspace_root.clone();
        let port = self.mcp_gateway_port;
        std::thread::spawn(move || {
            match launch_acp_ready_chrome(workspace_root.as_deref(), port) {
                Ok(outcome) => {
                    let _ = tx.send(FabricProbeEvent::WarmBrowserOutcome(outcome));
                }
                Err(err) => {
                    let _ = tx.send(FabricProbeEvent::ProbeError(err));
                }
            }
            if let Some(ctx) = &wake {
                design::request_data_repaint(ctx);
            }
        });
    }

    pub fn open_chrome_extensions_async(&mut self) {
        self.browser_launch_until = Some(Instant::now() + Duration::from_secs(8));
        let tx = self.tx.clone();
        let wake = self.repaint_ctx.clone();
        std::thread::spawn(move || {
            match open_chrome_extensions_page() {
                Ok(outcome) => {
                    let _ = tx.send(FabricProbeEvent::WarmBrowserOutcome(outcome));
                }
                Err(err) => {
                    let _ = tx.send(FabricProbeEvent::ProbeError(err));
                }
            }
            if let Some(ctx) = &wake {
                design::request_data_repaint(ctx);
            }
        });
    }

    pub fn clear_browser_circuit_breaker_and_refresh(&mut self) {
        // Optimistically clear UI state immediately; perform the SQLite & bridge JSON
        // mutations exclusively on the background worker thread.
        self.bridge.extension.circuit_breaker_until_unix = 0;
        self.bridge.extension.circuit_breaker_reason = None;
        if let Some(snap) = self.surface_safety.get_mut("gemini_web_tasks") {
            snap.circuit_breaker = None;
            snap.health = PoolHealthState::Healthy;
            snap.reset_at_unix = None;
        }
        self.gateway_recovery_failures = 0;
        self.bridge_last_polled = None;
        self.spawn_clear_surface_breaker_and_refresh("gemini_web_tasks".to_owned(), true);
    }

    pub fn clear_surface_circuit_breaker_and_refresh(&mut self, slug: &str) {
        let canon = PoolSurfaceKind::canonical_preference_slug(slug);
        if canon == "gemini_web_tasks" {
            self.clear_browser_circuit_breaker_and_refresh();
            return;
        }
        if let Some(snap) = self.surface_safety.get_mut(&canon) {
            snap.circuit_breaker = None;
            snap.health = PoolHealthState::Healthy;
            snap.reset_at_unix = None;
        }
        self.spawn_clear_surface_breaker_and_refresh(canon, false);
    }

    fn spawn_clear_surface_breaker_and_refresh(
        &mut self,
        canon_slug: String,
        clear_browser_bridge: bool,
    ) {
        let tx = self.tx.clone();
        let wake = self.repaint_ctx.clone();
        let workspace_root = self.workspace_root.clone();
        std::thread::spawn(move || {
            let cleared_via_bridge = if clear_browser_bridge {
                if let Some(ws_root) = workspace_root.as_deref() {
                    clear_browser_circuit_breaker(ws_root);
                    true
                } else {
                    false
                }
            } else {
                false
            };
            let (quota_windows, surface_safety) = match FabricRegistry::open_default() {
                Ok(reg) => {
                    if !cleared_via_bridge {
                        let _ = reg.clear_surface_circuit_breaker(&canon_slug);
                    }
                    (
                        reg.list_quota_windows().ok(),
                        Some(load_surface_safety_map(&reg)),
                    )
                }
                Err(_) => (None, None),
            };
            let (delegated_tasks, delegated_consultations, evolution_proposals) = workspace_root
                .as_deref()
                .map(read_workspace_runtime_snapshot)
                .unwrap_or_default();
            let _ = tx.send(FabricProbeEvent::WorkcellRefreshed {
                delegated_tasks,
                delegated_consultations,
                evolution_proposals,
                quota_windows,
                surface_safety,
                mcp_gateway: None,
            });
            if let Some(ctx) = &wake {
                design::request_data_repaint(ctx);
            }
        });
    }

    pub fn poll_bridge_reactive(&mut self, ctx: &egui::Context) {
        self.bind_repaint_ctx(ctx);
        if self.poll() {
            design::request_data_repaint(ctx);
        }
        let now = Instant::now();
        let mut browser_launch_settling = false;
        let mut browser_launch_final_probe = false;
        if let Some(until) = self.browser_launch_until {
            if now < until {
                browser_launch_settling = true;
            } else {
                self.browser_launch_until = None;
                browser_launch_final_probe = true;
            }
        }
        let now_unix = ai_personas::neural::now();
        let cooldown_remaining = self
            .bridge
            .extension
            .circuit_breaker_until_unix
            .saturating_sub(now_unix);
        let short_cooldown = cooldown_remaining > 0 && cooldown_remaining <= 120;
        let long_cooldown = cooldown_remaining > 120;
        let needs_gateway_recovery = self.workspace_root.is_some()
            && !self.mcp_gateway_live
            && self.gateway_recovery_failures < MAX_GATEWAY_RECOVERY_RETRIES;
        let has_active_work = self.active_delegated_task_count() > 0
            || !self.bridge.extension.active_sessions.is_empty()
            || short_cooldown
            || needs_gateway_recovery;
        let poll_interval =
            if has_active_work || browser_launch_settling || browser_launch_final_probe {
                Duration::from_secs(2)
            } else if long_cooldown {
                Duration::from_secs(30)
            } else {
                Duration::from_secs(6)
            };
        let current_gen = browser_bridge_generation();
        let gen_bumped = current_gen != self.bridge_last_generation;
        let timer_due = self
            .bridge_last_polled
            .is_none_or(|last| last.elapsed() >= poll_interval);
        if (gen_bumped || timer_due)
            && self
                .bridge_probing_flag
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            self.bridge_probing = true;
            self.bridge_last_polled = Some(now);
            self.bridge_last_generation = current_gen;
            let should_check_gateway = self.workspace_root.is_some()
                && (self.mcp_gateway_live
                    || self.gateway_recovery_failures < MAX_GATEWAY_RECOVERY_RETRIES);
            if should_check_gateway {
                self.gateway_last_checked = Some(now);
            }
            let tx = self.tx.clone();
            let workspace_root = self.workspace_root.clone();
            let prev_snapshot = self.bridge.clone();
            let prev_gw_live = self.mcp_gateway_live;
            let prev_gw_port = self.mcp_gateway_port;
            let prev_gw_token = self.mcp_lease_token.clone();
            let mut guard = ProbeFlagGuard::new(
                Arc::clone(&self.bridge_probing_flag),
                Some(ctx.clone()),
            );
            std::thread::spawn(move || {
                let (mcp_gateway_live, mcp_gateway) = if should_check_gateway {
                    if let Some(ref root) = workspace_root {
                        let (live, ep) = verify_or_recover_mcp_gateway(root, prev_gw_port);
                        (Some(live), ep)
                    } else {
                        (None, None)
                    }
                } else {
                    (None, None)
                };
                let snapshot = probe_browser_bridge_sync(workspace_root.as_deref());
                let snapshot_changed = !bridge_snapshots_equal(&prev_snapshot, &snapshot);
                let gw_changed = match (mcp_gateway_live, &mcp_gateway) {
                    (Some(live), Some((p, tok))) => {
                        live != prev_gw_live
                            || *p != prev_gw_port
                            || (!tok.trim().is_empty() && tok != &prev_gw_token)
                    }
                    (Some(live), None) => live != prev_gw_live,
                    (None, _) => false,
                };
                let _ = tx.send(FabricProbeEvent::BridgeStatusUpdated {
                    snapshot: Box::new(snapshot),
                    mcp_gateway_live,
                    mcp_gateway,
                });
                if !snapshot_changed && !gw_changed {
                    guard.suppress_wake();
                }
                drop(guard);
            });
        }
        if has_active_work {
            ctx.request_repaint_after(poll_interval);
        } else if self.bridge_last_polled.is_none() || browser_launch_settling {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
    }

    pub fn refresh_async(&mut self) {
        if self
            .probing_flag
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        self.probing = true;
        self.gateway_recovery_failures = 0;
        self.bridge_last_polled = None;
        let tx = self.tx.clone();
        let port = self.mcp_gateway_port;
        let token = self.mcp_lease_token.clone();
        let workspace_root = self.workspace_root.clone();
        let pref_gen = self.local_pref_generation;
        let guard = ProbeFlagGuard::new(
            Arc::clone(&self.probing_flag),
            self.repaint_ctx.clone(),
        );
        std::thread::spawn(move || {
            let _guard = guard;
            let mut active_port = port;
            let mut active_token = token;
            let mut mcp_gateway = None;
            if let Some(ref root) = workspace_root {
                if let Ok(ep) = ensure_workspace_mcp_gateway(root) {
                    active_port = ep.port;
                    active_token = ep.lease_token.clone();
                    mcp_gateway = Some((ep.port, ep.lease_token));
                }
            }
            let (delegated_tasks, delegated_consultations, evolution_proposals) = workspace_root
                .as_deref()
                .map(read_workspace_runtime_snapshot)
                .unwrap_or_default();
            match FabricRegistry::open_default().and_then(|r| {
                let report = discover_and_enroll_logged_in_subscriptions(&r);
                let pools = r.list_pools()?;
                let quota_windows = r.list_quota_windows().unwrap_or_default();
                let surface_safety = load_surface_safety_map(&r);
                let (surface_enabled, surface_models) = read_acp_surface_preferences(&r);
                let routing_strategy = r.get_routing_strategy().unwrap_or_default();
                let browser_budget_preset = r.get_browser_budget_preset().unwrap_or_default();
                let detected_browser_plan = r.get_detected_browser_plan().ok().flatten();
                Ok((
                    pools,
                    quota_windows,
                    surface_safety,
                    surface_enabled,
                    surface_models,
                    routing_strategy,
                    browser_budget_preset,
                    detected_browser_plan,
                    report,
                ))
            }) {
                Ok((
                    pools,
                    quota_windows,
                    surface_safety,
                    surface_enabled,
                    surface_models,
                    routing_strategy,
                    browser_budget_preset,
                    detected_browser_plan,
                    report,
                )) => {
                    let entitlements =
                        probe_entitlements_sync(active_port, &active_token, report);
                    let mut acp_probes = BTreeMap::new();
                    for agent in &entitlements.acp_agents {
                        if agent.installed
                            && matches!(
                                agent.transport,
                                AcpTransport::StdioAcp | AcpTransport::CodexAppServer
                            )
                        {
                            if let Some(Ok(models)) =
                                get_or_probe_acp_models(agent, false, Duration::from_secs(6))
                            {
                                acp_probes.insert(agent.id.clone(), models);
                            }
                        }
                    }
                    let _ = tx.send(FabricProbeEvent::Refreshed(Box::new(
                        FabricRefreshedPayload {
                            pools,
                            quota_windows,
                            surface_safety,
                            entitlements,
                            acp_probes,
                            surface_enabled,
                            surface_models,
                            routing_strategy,
                            browser_budget_preset,
                            detected_browser_plan,
                            delegated_tasks,
                            delegated_consultations,
                            evolution_proposals,
                            mcp_gateway,
                            pref_gen,
                        },
                    )));
                }
                Err(err) => {
                    let _ = tx.send(FabricProbeEvent::ProbeError(err));
                }
            }
        });
    }

    /// Live-discover real model catalogs from every installed `StdioAcp` agent
    /// (`antigravity`, `gemini_cli`, `opencode`, `codex`, plus `claude-agent-acp` if present)
    /// on a background thread with zero LLM tokens.
    pub fn probe_acp_models_async(&mut self) {
        if self
            .probing_acp_flag
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        self.probing_acp = true;
        let tx = self.tx.clone();
        let pref_gen = self.local_pref_generation;
        let guard = ProbeFlagGuard::new(
            Arc::clone(&self.probing_acp_flag),
            self.repaint_ctx.clone(),
        );
        std::thread::spawn(move || {
            let _guard = guard;
            let agents = scan_installed_acp_agents();
            let stdio_agents: Vec<AcpAgentDescriptor> = agents
                .into_iter()
                .filter(|a| {
                    a.installed
                        && matches!(
                            a.transport,
                            AcpTransport::StdioAcp | AcpTransport::CodexAppServer
                        )
                })
                .collect();
            let probes_mutex = std::sync::Mutex::new(BTreeMap::<String, AcpSessionModels>::new());
            std::thread::scope(|scope| {
                for agent in &stdio_agents {
                    let probes_ref = &probes_mutex;
                    scope.spawn(move || {
                        if let Some(Ok(models)) =
                            get_or_probe_acp_models(agent, true, Duration::from_secs(12))
                        {
                            if let Ok(mut guard) = probes_ref.lock() {
                                guard.insert(agent.id.clone(), models);
                            }
                        }
                    });
                }
            });
            let acp_probes = probes_mutex
                .into_inner()
                .unwrap_or_else(|e| e.into_inner());
            let (pools, quota_windows, surface_safety, surface_enabled, surface_models) =
                match FabricRegistry::open_default() {
                    Ok(r) => {
                        let _ = discover_and_enroll_logged_in_subscriptions(&r);
                        let pools = r.list_pools().ok();
                        let windows = r.list_quota_windows().ok();
                        let safety = Some(load_surface_safety_map(&r));
                        let (en, mods) = read_acp_surface_preferences(&r);
                        (pools, windows, safety, Some(en), Some(mods))
                    }
                    Err(_) => (None, None, None, None, None),
                };
            let _ = tx.send(FabricProbeEvent::AcpModelsProbed {
                acp_probes,
                pools,
                quota_windows,
                surface_safety,
                surface_enabled,
                surface_models,
                pref_gen,
            });
        });
    }

    pub fn refresh_workcell_async(&mut self) {
        let Some(root) = self.workspace_root.clone() else {
            return;
        };
        if self
            .workcell_probing_flag
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            self.workcell_refresh_queued = true;
            return;
        }
        self.workcell_probing = true;
        self.workcell_refresh_queued = false;
        let check_gateway = (!self.mcp_gateway_live
            && self.gateway_recovery_failures < MAX_GATEWAY_RECOVERY_RETRIES)
            || (self.mcp_gateway_live
                && self
                    .gateway_last_checked
                    .is_none_or(|last| last.elapsed() >= Duration::from_secs(5)));
        if check_gateway {
            self.gateway_last_checked = Some(Instant::now());
        }
        let cur_port = self.mcp_gateway_port;
        let tx = self.tx.clone();
        let guard = ProbeFlagGuard::new(
            Arc::clone(&self.workcell_probing_flag),
            self.repaint_ctx.clone(),
        );
        std::thread::spawn(move || {
            let _guard = guard;
            let (delegated_tasks, delegated_consultations, evolution_proposals) =
                read_workspace_runtime_snapshot(&root);
            let (quota_windows, surface_safety) = match FabricRegistry::open_default() {
                Ok(r) => (
                    r.list_quota_windows().ok(),
                    Some(load_surface_safety_map(&r)),
                ),
                Err(_) => (None, None),
            };
            let mcp_gateway = check_gateway
                .then(|| verify_or_recover_mcp_gateway(&root, cur_port));
            let _ = tx.send(FabricProbeEvent::WorkcellRefreshed {
                delegated_tasks,
                delegated_consultations,
                evolution_proposals,
                quota_windows,
                surface_safety,
                mcp_gateway,
            });
        });
    }

    fn recompute_google_lanes(&mut self) {
        self.google_lanes = GoogleAiSubLanes::from_pools(&self.pools);
        let has_gemini_pool = self.pools.iter().any(|p| is_gemini_web_surface(&p.surface));
        let google_signed_in = self
            .entitlements
            .as_ref()
            .is_some_and(|e| e.google_oauth_signed_in);
        if google_signed_in && !has_gemini_pool {
            self.google_lanes.gemini_tasks_connected_app = true;
        }
        if let Some(enabled) = self.gemini_enabled_override {
            self.google_lanes.gemini_tasks_connected_app = enabled;
        }
    }

    fn overlay_local_acp_overrides_onto_pools(&mut self) {
        if let Some(gemini_on) = self.gemini_enabled_override {
            for pool in &mut self.pools {
                if is_gemini_web_surface(&pool.surface) {
                    pool.enabled = gemini_on;
                }
            }
        }
        for (slug, &enabled) in &self.acp_enabled_overrides {
            for pool in &mut self.pools {
                if pool_matches_acp_pref(&pool.surface, slug) {
                    pool.enabled = enabled;
                }
            }
        }
        for (slug, selected) in &self.acp_model_overrides {
            for pool in &mut self.pools {
                if pool_matches_acp_pref(&pool.surface, slug) {
                    pool.default_model = selected.clone().or_else(|| {
                        canonical_acp_agent_id(slug)
                            .and_then(|id| self.acp_probes.get(id))
                            .and_then(|m| m.current_model_id.clone())
                    });
                }
            }
        }
    }

    fn apply_gemini_browser_enabled(&mut self, gemini_on: bool) {
        self.local_pref_generation = self.local_pref_generation.wrapping_add(1);
        self.gemini_enabled_override = Some(gemini_on);
        self.google_lanes.gemini_tasks_connected_app = gemini_on;
        for pool in &mut self.pools {
            if is_gemini_web_surface(&pool.surface) {
                pool.enabled = gemini_on;
            }
        }
        enqueue_fabric_pref_write(move || {
            if let Ok(reg) = FabricRegistry::open_default() {
                for slug in [
                    "gemini_web_tasks",
                    "gemini_web_chat",
                    "gemini_web_notebook",
                    "gemini_web_agent",
                ] {
                    let _ = reg.set_surface_enabled(slug, gemini_on);
                }
            }
        });
    }

    fn apply_acp_surface_enabled(&mut self, pref_slug: &str, enabled: bool) {
        let safe_slug = acp_pref_slug(pref_slug);
        self.local_pref_generation = self.local_pref_generation.wrapping_add(1);
        self.acp_enabled_overrides
            .insert(safe_slug.clone(), enabled);
        for pool in &mut self.pools {
            if pool_matches_acp_pref(&pool.surface, &safe_slug) {
                pool.enabled = enabled;
            }
        }
        self.recompute_google_lanes();
        enqueue_fabric_pref_write(move || {
            if let Ok(reg) = FabricRegistry::open_default() {
                let _ = reg.set_surface_enabled(&safe_slug, enabled);
            }
        });
    }

    fn apply_acp_surface_default_model(&mut self, pref_slug: &str, selected_model: Option<String>) {
        let safe_slug = acp_pref_slug(pref_slug);
        let clean = selected_model
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        self.local_pref_generation = self.local_pref_generation.wrapping_add(1);
        self.acp_model_overrides
            .insert(safe_slug.clone(), clean.clone());
        let fallback_default = canonical_acp_agent_id(&safe_slug)
            .and_then(|id| self.acp_probes.get(id))
            .and_then(|m| m.current_model_id.clone());
        for pool in &mut self.pools {
            if pool_matches_acp_pref(&pool.surface, &safe_slug) {
                pool.default_model = clean.clone().or_else(|| fallback_default.clone());
            }
        }
        enqueue_fabric_pref_write(move || {
            if let Ok(reg) = FabricRegistry::open_default() {
                let _ = reg.set_surface_default_model(&safe_slug, clean.as_deref());
            }
        });
    }

    pub fn set_routing_strategy_async(&mut self, strategy: RoutingStrategy) {
        let prev = self.routing_strategy;
        self.local_pref_generation = self.local_pref_generation.wrapping_add(1);
        let pref_gen = self.local_pref_generation;
        self.routing_strategy = strategy;
        if strategy == RoutingStrategy::StrictZeroRetention {
            self.confidential_workspace = true;
        } else if prev == RoutingStrategy::StrictZeroRetention {
            self.confidential_workspace = false;
        }
        let fallback_preset = self.browser_budget_preset;
        let tx = self.tx.clone();
        let wake = self.repaint_ctx.clone();
        enqueue_fabric_pref_write(move || {
            match FabricRegistry::open_default() {
                Ok(reg) => {
                    if let Err(err) = reg.set_routing_strategy(strategy) {
                        let _ = tx.send(FabricProbeEvent::ProbeError(err));
                    } else {
                        let routing_strategy = reg.get_routing_strategy().unwrap_or(strategy);
                        let browser_budget_preset =
                            reg.get_browser_budget_preset().unwrap_or(fallback_preset);
                        let detected_browser_plan = reg.get_detected_browser_plan().ok().flatten();
                        let surface_safety = Some(load_surface_safety_map(&reg));
                        let _ = tx.send(FabricProbeEvent::PortfolioSettingsUpdated {
                            routing_strategy,
                            browser_budget_preset,
                            detected_browser_plan,
                            surface_safety,
                            pref_gen,
                        });
                    }
                }
                Err(err) => {
                    let _ = tx.send(FabricProbeEvent::ProbeError(err));
                }
            }
            if let Some(ctx) = &wake {
                design::request_data_repaint(ctx);
            }
        });
    }

    pub fn set_browser_budget_preset_async(&mut self, preset: BrowserBudgetPreset) {
        self.local_pref_generation = self.local_pref_generation.wrapping_add(1);
        let pref_gen = self.local_pref_generation;
        self.browser_budget_preset = preset;
        let fallback_strategy = self.routing_strategy;
        let tx = self.tx.clone();
        let wake = self.repaint_ctx.clone();
        enqueue_fabric_pref_write(move || {
            match FabricRegistry::open_default() {
                Ok(reg) => {
                    if let Err(err) = reg.set_browser_budget_preset(preset) {
                        let _ = tx.send(FabricProbeEvent::ProbeError(err));
                    } else {
                        let routing_strategy =
                            reg.get_routing_strategy().unwrap_or(fallback_strategy);
                        let browser_budget_preset =
                            reg.get_browser_budget_preset().unwrap_or(preset);
                        let detected_browser_plan = reg.get_detected_browser_plan().ok().flatten();
                        let surface_safety = Some(load_surface_safety_map(&reg));
                        let _ = tx.send(FabricProbeEvent::PortfolioSettingsUpdated {
                            routing_strategy,
                            browser_budget_preset,
                            detected_browser_plan,
                            surface_safety,
                            pref_gen,
                        });
                    }
                }
                Err(err) => {
                    let _ = tx.send(FabricProbeEvent::ProbeError(err));
                }
            }
            if let Some(ctx) = &wake {
                design::request_data_repaint(ctx);
            }
        });
    }

    fn sync_entitlement_mcp_urls(&mut self) {
        if let Some(ent) = &mut self.entitlements {
            ent.mcp_gateway_url = format!("http://127.0.0.1:{}/mcp", self.mcp_gateway_port);
            ent.workcell_companion_url =
                format!("http://127.0.0.1:{}/workcell", self.mcp_gateway_port);
            let cfg = build_loopback_mcp_config(self.mcp_gateway_port, &self.mcp_lease_token);
            ent.mcp_pairing_snippet =
                serde_json::to_string_pretty(&cfg).unwrap_or_else(|_| cfg.to_string());
        }
    }

    fn apply_gateway_update(
        &mut self,
        mcp_gateway_live: Option<bool>,
        mcp_gateway: Option<(u16, String)>,
    ) -> bool {
        let mut updated = false;
        if let Some(live) = mcp_gateway_live {
            if live {
                self.gateway_recovery_failures = 0;
            } else {
                self.gateway_recovery_failures = self.gateway_recovery_failures.saturating_add(1);
            }
            if self.mcp_gateway_live != live {
                self.mcp_gateway_live = live;
                updated = true;
            }
        }
        if let Some((gw_port, gw_token)) = mcp_gateway {
            let port_changed = self.mcp_gateway_port != gw_port;
            let token_changed = !gw_token.trim().is_empty() && self.mcp_lease_token != gw_token;
            if port_changed || token_changed {
                self.mcp_gateway_port = gw_port;
                if !gw_token.trim().is_empty() {
                    self.mcp_lease_token = gw_token;
                }
                self.sync_entitlement_mcp_urls();
                updated = true;
            }
        }
        updated
    }

    fn acp_agents_snapshot(&mut self) -> Vec<AcpAgentDescriptor> {
        if let Some(ent) = &self.entitlements {
            if !ent.acp_agents.is_empty() {
                return ent.acp_agents.clone();
            }
        }
        if !self.probing && self.last_error.is_none() {
            self.refresh_async();
        }
        Vec::new()
    }

    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        let mut rerun_workcell = false;
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                FabricProbeEvent::Refreshed(payload) => {
                    let FabricRefreshedPayload {
                        pools,
                        quota_windows,
                        surface_safety,
                        entitlements,
                        acp_probes,
                        surface_enabled,
                        surface_models,
                        routing_strategy,
                        browser_budget_preset,
                        detected_browser_plan,
                        delegated_tasks,
                        delegated_consultations,
                        evolution_proposals,
                        mcp_gateway,
                        pref_gen,
                    } = *payload;
                    changed = true;
                    self.probing = false;
                    if let Some((gw_port, gw_token)) = mcp_gateway {
                        self.mcp_gateway_port = gw_port;
                        if !gw_token.trim().is_empty() {
                            self.mcp_lease_token = gw_token;
                        }
                        self.mcp_gateway_live = true;
                        self.gateway_recovery_failures = 0;
                        self.gateway_last_checked = Some(Instant::now());
                    } else if self.workspace_root.is_some() {
                        self.mcp_gateway_live = false;
                        self.gateway_recovery_failures =
                            self.gateway_recovery_failures.saturating_add(1);
                    }
                    for (agent_id, models) in acp_probes {
                        self.acp_probes.insert(agent_id, models);
                    }
                    self.pools = pools;
                    self.quota_windows = quota_windows;
                    self.surface_safety = surface_safety;
                    self.entitlements = Some(entitlements);
                    self.sync_entitlement_mcp_urls();
                    self.delegated_tasks = delegated_tasks;
                    self.delegated_consultations = delegated_consultations;
                    self.set_evolution_proposals(evolution_proposals);
                    self.detected_browser_plan = detected_browser_plan;
                    self.last_error = None;
                    if pref_gen == self.local_pref_generation {
                        self.gemini_enabled_override = None;
                        self.acp_enabled_overrides = surface_enabled;
                        self.acp_model_overrides = surface_models
                            .into_iter()
                            .map(|(k, v)| (k, Some(v)))
                            .collect();
                        self.routing_strategy = routing_strategy;
                        self.browser_budget_preset = browser_budget_preset;
                        if routing_strategy == RoutingStrategy::StrictZeroRetention {
                            self.confidential_workspace = true;
                        }
                    } else {
                        self.overlay_local_acp_overrides_onto_pools();
                    }
                    self.recompute_google_lanes();
                }
                FabricProbeEvent::PortfolioSettingsUpdated {
                    routing_strategy,
                    browser_budget_preset,
                    detected_browser_plan,
                    surface_safety,
                    pref_gen,
                } => {
                    changed = true;
                    self.detected_browser_plan = detected_browser_plan;
                    self.last_error = None;
                    if pref_gen == self.local_pref_generation {
                        self.routing_strategy = routing_strategy;
                        self.browser_budget_preset = browser_budget_preset;
                        if routing_strategy == RoutingStrategy::StrictZeroRetention {
                            self.confidential_workspace = true;
                        }
                        if let Some(safety) = surface_safety {
                            self.surface_safety = safety;
                        }
                    }
                }
                FabricProbeEvent::AcpModelsProbed {
                    acp_probes,
                    pools,
                    quota_windows,
                    surface_safety,
                    surface_enabled,
                    surface_models,
                    pref_gen,
                } => {
                    changed = true;
                    self.probing_acp = false;
                    for (agent_id, models) in acp_probes {
                        self.acp_probes.insert(agent_id, models);
                    }
                    if let Some(pools) = pools {
                        self.pools = pools;
                    }
                    if let Some(windows) = quota_windows {
                        self.quota_windows = windows;
                    }
                    if let Some(safety) = surface_safety {
                        self.surface_safety = safety;
                    }
                    if pref_gen == self.local_pref_generation {
                        if let Some(en) = surface_enabled {
                            self.acp_enabled_overrides = en;
                        }
                        if let Some(mods) = surface_models {
                            self.acp_model_overrides =
                                mods.into_iter().map(|(k, v)| (k, Some(v))).collect();
                        }
                    } else {
                        self.overlay_local_acp_overrides_onto_pools();
                    }
                    self.recompute_google_lanes();
                }
                FabricProbeEvent::WorkcellRefreshed {
                    delegated_tasks,
                    delegated_consultations,
                    evolution_proposals,
                    quota_windows,
                    surface_safety,
                    mcp_gateway,
                } => {
                    changed = true;
                    self.workcell_probing = false;
                    self.delegated_tasks = delegated_tasks;
                    self.delegated_consultations = delegated_consultations;
                    self.set_evolution_proposals(evolution_proposals);
                    if let Some(windows) = quota_windows {
                        self.quota_windows = windows;
                    }
                    if let Some(safety) = surface_safety {
                        self.surface_safety = safety;
                    }
                    if let Some((live, ep)) = mcp_gateway {
                        self.apply_gateway_update(Some(live), ep);
                    }
                    if self.workcell_refresh_queued {
                        rerun_workcell = true;
                    }
                }
                FabricProbeEvent::BridgeStatusUpdated {
                    snapshot,
                    mcp_gateway_live,
                    mcp_gateway,
                } => {
                    self.bridge_probing = false;
                    let snapshot = *snapshot;
                    if !bridge_snapshots_equal(&self.bridge, &snapshot) {
                        changed = true;
                    }
                    self.bridge = snapshot;
                    if self.apply_gateway_update(mcp_gateway_live, mcp_gateway) {
                        changed = true;
                    }
                }
                FabricProbeEvent::WarmBrowserOutcome(outcome) => {
                    changed = true;
                    self.last_browser_outcome = Some(outcome);
                    self.last_error = None;
                    self.bridge_last_polled = None;
                    self.browser_launch_until = Some(Instant::now() + Duration::from_secs(6));
                }
                FabricProbeEvent::ProbeError(err) => {
                    changed = true;
                    self.last_error = Some(err);
                }
            }
        }
        // Reconcile per-lane probing flags with their RAII atomic flags so worker
        // errors or panics clear ONLY their own lane and never hang a flag true.
        if self.probing && !self.probing_flag.load(Ordering::Acquire) {
            self.probing = false;
            changed = true;
        }
        if self.probing_acp && !self.probing_acp_flag.load(Ordering::Acquire) {
            self.probing_acp = false;
            changed = true;
        }
        if self.workcell_probing && !self.workcell_probing_flag.load(Ordering::Acquire) {
            self.workcell_probing = false;
            changed = true;
            if self.workcell_refresh_queued {
                rerun_workcell = true;
            }
        }
        if self.bridge_probing && !self.bridge_probing_flag.load(Ordering::Acquire) {
            self.bridge_probing = false;
            changed = true;
        }
        if rerun_workcell {
            self.refresh_workcell_async();
        }
        changed
    }

    pub fn active_pool_count(&self) -> usize {
        self.pools.iter().filter(|p| p.enabled).count()
    }

    pub fn active_delegated_task_count(&self) -> usize {
        let now = ai_personas::neural::now();
        self.delegated_tasks
            .iter()
            .filter(|t| {
                matches!(
                    t.status.as_str(),
                    "queued" | "running" | "waiting_consultation"
                ) && now <= t.lease_expires_at
            })
            .count()
    }

    pub fn pending_consultation_count(&self) -> usize {
        self.delegated_consultations
            .iter()
            .filter(|c| c.status == "pending")
            .count()
    }
}

fn load_surface_safety_map(reg: &FabricRegistry) -> BTreeMap<String, SurfaceSafetySnapshot> {
    let mut out = BTreeMap::new();
    if let Ok(list) = reg.list_surface_safety(ai_personas::fabric::now_unix_ms()) {
        for snap in list {
            out.insert(snap.surface_slug.clone(), snap);
        }
    }
    out
}

fn safety_has_active_breaker_or_cooldown(safety: &SurfaceSafetySnapshot, now_unix: u64) -> bool {
    if safety
        .circuit_breaker
        .as_ref()
        .is_some_and(|cb| cb.requires_manual_reset || cb.reset_at_unix > now_unix)
    {
        return true;
    }
    match &safety.health {
        PoolHealthState::CircuitOpen {
            reset_at_unix,
            requires_manual_reset,
            ..
        } => *requires_manual_reset || *reset_at_unix > now_unix,
        PoolHealthState::Cooldown { reset_at_unix, .. }
        | PoolHealthState::Exhausted { reset_at_unix } => *reset_at_unix > now_unix,
        PoolHealthState::RateLimited { retry_after_unix } => *retry_after_unix > now_unix,
        _ => false,
    }
}

fn parse_plan_tier_label(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "consumer_plan"
            | "paid_api_zero_retention"
            | "self_hosted_private"
            | "unknown"
            | "default"
            | "auto"
            | "none"
            | "free"
            | "standard"
    ) {
        return None;
    }
    if lower.contains("pro+")
        || lower.contains("pro_plus")
        || lower.contains("pro-plus")
        || lower.contains("pro plus")
        || lower.contains("proplus")
    {
        return Some("Pro+");
    }
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.contains(&"ultra") || lower.contains("aiultra") {
        return Some("Ultra");
    }
    if tokens.contains(&"pro") && tokens.contains(&"plus") {
        return Some("Pro+");
    }
    if tokens.contains(&"max") {
        return Some("Max");
    }
    if tokens.contains(&"pro")
        || lower.contains("aipro")
        || lower.contains("gemini_advanced")
        || lower.contains("gemini advanced")
    {
        return Some("Pro");
    }
    if tokens.contains(&"plus") {
        return Some("Plus");
    }
    if tokens.contains(&"colab") {
        return Some("Colab");
    }
    if tokens.contains(&"local") {
        return Some("Local");
    }
    if tokens.contains(&"api") || tokens.contains(&"payg") {
        return Some("API");
    }
    None
}

fn parse_pool_label_plan_tier(label: &str) -> Option<&'static str> {
    let lower = label.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.contains("ai ultra") || lower.contains("gemini ultra") {
        return Some("Ultra");
    }
    if lower.contains("pro+") || lower.contains("pro plus") || lower.contains("pro_plus") {
        return Some("Pro+");
    }
    if lower.contains("claude max") || lower.contains("max 5x") || lower.contains("max 20x") {
        return Some("Max");
    }
    if lower.contains("ai pro")
        || lower.contains("colab pro")
        || lower.contains("claude pro")
        || lower.contains("chatgpt pro")
        || lower.contains("gemini advanced")
    {
        return Some("Pro");
    }
    if lower.contains("chatgpt plus") || lower.contains("codex plus") {
        return Some("Plus");
    }
    None
}

fn browser_plan_tier_badge(tier: BrowserPlanTier) -> Option<&'static str> {
    match tier {
        BrowserPlanTier::Ultra => Some("Ultra"),
        BrowserPlanTier::Pro => Some("Pro"),
        BrowserPlanTier::Standard => None,
    }
}

fn parse_bridge_model_plan_tier(model: &str) -> Option<&'static str> {
    let lower = model.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.contains(&"ultra") {
        return Some("Ultra");
    }
    if lower.contains("pro+") || lower.contains("pro plus") || lower.contains("pro_plus") {
        return Some("Pro+");
    }
    if lower.contains("ai pro")
        || lower.contains("google one pro")
        || lower.contains("gemini advanced")
        || lower.contains("pro plan")
        || lower.starts_with("pro ·")
    {
        return Some("Pro");
    }
    None
}

fn resolve_surface_plan_tier_badge(
    pool: Option<&EnrolledPool>,
    safety: &SurfaceSafetySnapshot,
    detected_browser_plan: Option<BrowserPlanTier>,
    bridge_detected_model: Option<&str>,
) -> Option<&'static str> {
    if let Some(badge) = pool
        .and_then(|pl| pl.plan_slug.as_deref())
        .and_then(parse_plan_tier_label)
    {
        return Some(badge);
    }

    if safety.surface == PoolSurfaceKind::GeminiWebTasks {
        if let Some(badge) = detected_browser_plan.and_then(browser_plan_tier_badge) {
            return Some(badge);
        }
        if let Some(badge) = bridge_detected_model.and_then(parse_bridge_model_plan_tier) {
            return Some(badge);
        }
    }

    if let Some(badge) = pool.and_then(|pl| parse_pool_label_plan_tier(&pl.label)) {
        return Some(badge);
    }

    match safety.surface {
        PoolSurfaceKind::LocalLlm | PoolSurfaceKind::RemoteEndpoint => Some("Local"),
        PoolSurfaceKind::ColabCu => Some("Colab"),
        PoolSurfaceKind::GeminiApiCredits
        | PoolSurfaceKind::AnthropicApiKey
        | PoolSurfaceKind::OpenRouterApi
        | PoolSurfaceKind::PlatformApi => Some("API"),
        PoolSurfaceKind::GeminiWebTasks
        | PoolSurfaceKind::Antigravity
        | PoolSurfaceKind::GeminiCli
        | PoolSurfaceKind::ClaudeSubscription
        | PoolSurfaceKind::OpenCode
        | PoolSurfaceKind::CodexAcp
        | PoolSurfaceKind::ChatgptCodexResponses => None,
    }
}

fn format_compact_units(value: f64) -> String {
    let clean = if value.abs() < 0.05 { 0.0 } else { value };
    if (clean - clean.round()).abs() < 0.05 {
        format!("{:.0}", clean.round())
    } else {
        format!("{clean:.1}")
    }
}

#[allow(clippy::too_many_arguments)]
fn render_surface_safety_pills(
    ui: &mut egui::Ui,
    p: &theme::Palette,
    pool: Option<&EnrolledPool>,
    safety: &SurfaceSafetySnapshot,
    detected_browser_plan: Option<BrowserPlanTier>,
    bridge_detected_model: Option<&str>,
    compact: bool,
) {
    let now_unix = ai_personas::fabric::now_unix_secs();
    let cap = safety.envelope.max_concurrent_inflight;
    let plan_tier = resolve_surface_plan_tier_badge(
        pool,
        safety,
        detected_browser_plan,
        bridge_detected_model,
    );

    let header_line = match plan_tier {
        Some(tier) => format!(
            "Surface safety ({} · {tier}) · {}/{cap} in-flight",
            safety.surface_slug, safety.active_inflight
        ),
        None => format!(
            "Surface safety ({}) · {}/{cap} in-flight",
            safety.surface_slug, safety.active_inflight
        ),
    };
    let mut tip_lines = vec![header_line];

    let mut budget_parts = Vec::new();
    if let Some(rpm) = safety.envelope.max_requests_per_minute {
        let rem = rpm.saturating_sub(safety.used_last_minute);
        budget_parts.push(format!("{}/{rpm} RPM used ({rem} left)", safety.used_last_minute));
    }
    if let Some(rph) = safety.envelope.max_requests_per_hour {
        let rem = rph.saturating_sub(safety.used_last_hour);
        budget_parts.push(format!("{}/{rph}/hr used ({rem} left)", safety.used_last_hour));
    }
    if let Some(rpd) = safety.envelope.max_requests_per_day {
        let rem = rpd.saturating_sub(safety.used_last_day);
        budget_parts.push(format!("{}/{rpd}/day used ({rem} left)", safety.used_last_day));
    }
    if !budget_parts.is_empty() {
        tip_lines.push(format!("Budget: {}", budget_parts.join(" · ")));
    }
    if let Some(h) = safety.headroom.filter(|v| v.is_finite()) {
        tip_lines.push(format!(
            "Headroom: {:.0}%",
            (h.clamp(0.0, 1.0) * 100.0).round()
        ));
    }
    let unit_suffix = if safety.surface == PoolSurfaceKind::ColabCu {
        " CU"
    } else {
        " units"
    };
    let remaining_units = safety.remaining_units.filter(|v| v.is_finite());
    let total_units = safety
        .total_units
        .filter(|v| v.is_finite() && *v > 0.0)
        .or_else(|| {
            pool.and_then(|pl| pl.included_units)
                .filter(|v| v.is_finite() && *v > 0.0)
        });
    match (remaining_units, total_units) {
        (Some(rem), Some(total)) => {
            tip_lines.push(format!(
                "Remaining units: {}/{}{unit_suffix}",
                format_compact_units(rem),
                format_compact_units(total)
            ));
        }
        (Some(rem), None) => {
            tip_lines.push(format!(
                "Remaining units: {}{unit_suffix}",
                format_compact_units(rem)
            ));
        }
        (None, Some(total)) => {
            tip_lines.push(format!(
                "Included units: {}{unit_suffix}",
                format_compact_units(total)
            ));
        }
        (None, None) => {}
    }
    if let Some(price) = pool
        .and_then(|pl| pl.monthly_list_usd)
        .filter(|v| v.is_finite() && *v > 0.0)
    {
        tip_lines.push(format!("Plan list price: ${price:.2}/mo"));
    }
    if let Some(cb) = &safety.circuit_breaker {
        if cb.requires_manual_reset || cb.reset_at_unix > now_unix {
            tip_lines.push(format!(
                "Circuit breaker ({}×): {}",
                cb.trip_count.max(1),
                cb.reason
            ));
        }
    }
    let tip = tip_lines.join("\n");

    // (1) Plan tier pill (when known)
    if let Some(tier_lbl) = plan_tier {
        let tier_tone = match tier_lbl {
            "Ultra" | "Max" | "Pro+" => p.purple,
            "Pro" | "Plus" => p.accent,
            "Colab" => p.blue,
            "Local" => p.teal,
            _ => p.muted,
        };
        design::pill_tag(ui, tier_lbl, tier_tone, true, false).on_hover_text(&tip);
    }

    // (2) Inflight slots pill (`0/1`, `2/2`)
    let slot_tone = if safety.active_inflight >= cap && cap > 0 {
        p.amber
    } else if safety.active_inflight > 0 {
        p.teal
    } else {
        p.muted
    };
    let slot_lbl = format!("{}/{cap}", safety.active_inflight);
    design::pill_tag(ui, &slot_lbl, slot_tone, true, safety.active_inflight > 0)
        .on_hover_text(&tip);

    // (3) Remaining hourly/daily budget pill (covering Gemini Web, CLI ACPs, and Codex;
    // falling back to `{rem_m}/{rpm} RPM` for paid APIs)
    match (
        safety.envelope.max_requests_per_hour,
        safety.envelope.max_requests_per_day,
    ) {
        (Some(rph), Some(rpd)) if rph > 0 && rpd > 0 => {
            let rem_h = rph.saturating_sub(safety.used_last_hour);
            let rem_d = rpd.saturating_sub(safety.used_last_day);
            let vel_tone = if rem_h == 0 || rem_d == 0 {
                p.coral
            } else if rem_h.saturating_mul(4) <= rph || rem_d.saturating_mul(4) <= rpd {
                p.amber
            } else {
                p.muted
            };
            let vel_lbl = if compact {
                format!("{rem_h}/{rph}h left")
            } else {
                format!("{rem_h}/{rph}h · {rem_d}/{rpd}d left")
            };
            design::pill_tag(ui, &vel_lbl, vel_tone, true, false).on_hover_text(&tip);
        }
        (Some(rph), _) if rph > 0 => {
            let rem_h = rph.saturating_sub(safety.used_last_hour);
            let vel_tone = if rem_h == 0 {
                p.coral
            } else if rem_h.saturating_mul(4) <= rph {
                p.amber
            } else {
                p.muted
            };
            design::pill_tag(ui, &format!("{rem_h}/{rph}h left"), vel_tone, true, false)
                .on_hover_text(&tip);
        }
        (None, Some(rpd)) if rpd > 0 => {
            let rem_d = rpd.saturating_sub(safety.used_last_day);
            let vel_tone = if rem_d == 0 {
                p.coral
            } else if rem_d.saturating_mul(4) <= rpd {
                p.amber
            } else {
                p.muted
            };
            design::pill_tag(ui, &format!("{rem_d}/{rpd}d left"), vel_tone, true, false)
                .on_hover_text(&tip);
        }
        _ => {
            if let Some(rpm) = safety.envelope.max_requests_per_minute.filter(|&v| v > 0) {
                let rem_m = rpm.saturating_sub(safety.used_last_minute);
                let vel_tone = if rem_m == 0 {
                    p.coral
                } else if rem_m.saturating_mul(4) <= rpm {
                    p.amber
                } else {
                    p.muted
                };
                design::pill_tag(ui, &format!("{rem_m}/{rpm} RPM"), vel_tone, true, false)
                    .on_hover_text(&tip);
            }
        }
    }

    // (4) Active breaker / exhausted / cooldown pill
    let active_cb = safety
        .circuit_breaker
        .as_ref()
        .filter(|cb| cb.requires_manual_reset || cb.reset_at_unix > now_unix);
    if let Some(cb) = active_cb {
        let lbl = if cb.reset_at_unix > now_unix {
            format!(
                "BREAKER · {}",
                format_cooldown_remaining(cb.reset_at_unix.saturating_sub(now_unix) as i64)
            )
        } else {
            "BREAKER · RESET".to_owned()
        };
        design::pill_tag(ui, &lbl, p.coral, true, true).on_hover_text(&tip);
    } else {
        match &safety.health {
            PoolHealthState::CircuitOpen {
                reset_at_unix,
                requires_manual_reset,
                ..
            } if *requires_manual_reset || *reset_at_unix > now_unix => {
                let lbl = if *reset_at_unix > now_unix {
                    format!(
                        "BREAKER · {}",
                        format_cooldown_remaining(reset_at_unix.saturating_sub(now_unix) as i64)
                    )
                } else {
                    "BREAKER · RESET".to_owned()
                };
                design::pill_tag(ui, &lbl, p.coral, true, true).on_hover_text(&tip);
            }
            PoolHealthState::Exhausted { reset_at_unix } if *reset_at_unix > now_unix => {
                design::pill_tag(
                    ui,
                    &format!(
                        "EXHAUSTED · {}",
                        format_cooldown_remaining(reset_at_unix.saturating_sub(now_unix) as i64)
                    ),
                    p.coral,
                    true,
                    false,
                )
                .on_hover_text(&tip);
            }
            PoolHealthState::Cooldown { reset_at_unix, .. } if *reset_at_unix > now_unix => {
                design::pill_tag(
                    ui,
                    &format!(
                        "COOLDOWN {}",
                        format_cooldown_remaining(reset_at_unix.saturating_sub(now_unix) as i64)
                    ),
                    p.amber,
                    true,
                    false,
                )
                .on_hover_text(&tip);
            }
            PoolHealthState::RateLimited { retry_after_unix } if *retry_after_unix > now_unix => {
                design::pill_tag(
                    ui,
                    &format!(
                        "COOLDOWN {}",
                        format_cooldown_remaining(retry_after_unix.saturating_sub(now_unix) as i64)
                    ),
                    p.amber,
                    true,
                    false,
                )
                .on_hover_text(&tip);
            }
            _ => {}
        }
    }
}

fn read_acp_surface_preferences(
    reg: &FabricRegistry,
) -> (BTreeMap<String, bool>, BTreeMap<String, String>) {
    let mut enabled = BTreeMap::new();
    let mut models = BTreeMap::new();
    for &slug in BUILTIN_ACP_PREF_SLUGS {
        enabled.insert(slug.to_owned(), !reg.is_surface_explicitly_disabled(slug));
        if let Some(m) = reg.preferred_surface_model(slug) {
            models.insert(slug.to_owned(), m);
        }
    }
    (enabled, models)
}

fn non_empty_str(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

#[derive(Clone, Default)]
struct CachedTaskObjectMeta {
    effective_model: Option<String>,
    effective_model_name: Option<String>,
    brief_model: Option<String>,
    execution_surface: Option<String>,
    execution_transport: Option<String>,
    failover_reason: Option<String>,
}

static TASK_OBJECT_META_CACHE: OnceLock<Mutex<HashMap<String, CachedTaskObjectMeta>>> =
    OnceLock::new();

fn load_cached_task_object_meta(db: &Connection, digest: &str) -> CachedTaskObjectMeta {
    let cache = TASK_OBJECT_META_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(hit) = guard.get(digest) {
            return hit.clone();
        }
    }
    let meta = db
        .prepare_cached("SELECT bytes FROM objects WHERE digest=?1")
        .ok()
        .and_then(|mut stmt| {
            stmt.query_row(params![digest], |r| r.get::<_, Vec<u8>>(0))
                .optional()
                .ok()
                .flatten()
        })
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .map(|obj| CachedTaskObjectMeta {
            effective_model: non_empty_str(obj.get("effective_model").and_then(|v| v.as_str())),
            effective_model_name: non_empty_str(
                obj.get("effective_model_name").and_then(|v| v.as_str()),
            ),
            brief_model: non_empty_str(obj.get("model").and_then(|v| v.as_str())),
            execution_surface: non_empty_str(obj.get("execution_surface").and_then(|v| v.as_str())),
            execution_transport: non_empty_str(
                obj.get("execution_transport").and_then(|v| v.as_str()),
            ),
            failover_reason: non_empty_str(obj.get("failover_reason").and_then(|v| v.as_str())),
        })
        .unwrap_or_default();
    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= TASK_OBJECT_META_CACHE_CAP {
            guard.clear();
        }
        guard.insert(digest.to_owned(), meta.clone());
    }
    meta
}

#[derive(Default)]
struct ResolvedTaskSqliteFields {
    model: Option<String>,
    model_name: Option<String>,
    execution_surface: Option<String>,
    execution_transport: Option<String>,
    failover_reason: Option<String>,
}

fn resolve_task_fields_from_sqlite(
    db: &Connection,
    has_model_cols: bool,
    has_exec_cols: bool,
    task_id: &str,
) -> ResolvedTaskSqliteFields {
    type RawTaskRow = (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let sql = match (has_model_cols, has_exec_cols) {
        (true, true) => {
            "SELECT effective_model, effective_model_name, execution_surface, execution_transport, failover_reason, result_digest, brief_digest FROM delegated_tasks WHERE task_id=?1"
        }
        (true, false) => {
            "SELECT effective_model, effective_model_name, NULL, NULL, NULL, result_digest, brief_digest FROM delegated_tasks WHERE task_id=?1"
        }
        (false, true) => {
            "SELECT NULL, NULL, execution_surface, execution_transport, failover_reason, result_digest, brief_digest FROM delegated_tasks WHERE task_id=?1"
        }
        (false, false) => {
            "SELECT NULL, NULL, NULL, NULL, NULL, result_digest, brief_digest FROM delegated_tasks WHERE task_id=?1"
        }
    };
    let row: Option<RawTaskRow> = db
        .prepare_cached(sql)
        .ok()
        .and_then(|mut stmt| {
            stmt.query_row(params![task_id], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            })
            .optional()
            .ok()
            .flatten()
        });
    let Some((
        col_model,
        col_name,
        col_surface,
        col_transport,
        col_reason,
        result_digest,
        brief_digest,
    )) = row
    else {
        return ResolvedTaskSqliteFields::default();
    };
    let mut out = ResolvedTaskSqliteFields {
        model: non_empty_str(col_model.as_deref()),
        model_name: non_empty_str(col_name.as_deref()),
        execution_surface: non_empty_str(col_surface.as_deref()),
        execution_transport: non_empty_str(col_transport.as_deref()),
        failover_reason: non_empty_str(col_reason.as_deref()),
    };
    if out.model.is_none()
        || out.model_name.is_none()
        || out.execution_surface.is_none()
        || out.execution_transport.is_none()
    {
        if let Some(digest) = result_digest.as_deref().filter(|d| !d.is_empty()) {
            let meta = load_cached_task_object_meta(db, digest);
            if out.model.is_none() {
                out.model = meta.effective_model;
            }
            if out.model_name.is_none() {
                out.model_name = meta.effective_model_name;
            }
            if out.execution_surface.is_none() {
                out.execution_surface = meta.execution_surface;
            }
            if out.execution_transport.is_none() {
                out.execution_transport = meta.execution_transport;
            }
            if out.failover_reason.is_none() {
                out.failover_reason = meta.failover_reason;
            }
        }
    }
    if out.model.is_none() {
        if let Some(digest) = brief_digest.as_deref().filter(|d| !d.is_empty()) {
            out.model = load_cached_task_object_meta(db, digest).brief_model;
        }
    }
    out
}

fn verify_or_recover_mcp_gateway(
    root: &Path,
    current_port: u16,
) -> (bool, Option<(u16, String)>) {
    if let Some(ep) = probe_workspace_mcp_gateway(current_port, root) {
        return (true, Some((ep.port, ep.lease_token)));
    }
    match ensure_workspace_mcp_gateway(root) {
        Ok(ep) => (true, Some((ep.port, ep.lease_token))),
        Err(_) => (false, None),
    }
}

fn browser_sessions_equal(a: &[BrowserAcpSessionInfo], b: &[BrowserAcpSessionInfo]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b.iter()).all(|(x, y)| {
            x.task_id == y.task_id
                && x.mode == y.mode
                && x.phase == y.phase
                && x.model_name == y.model_name
                && x.tab_url == y.tab_url
                && x.stream_bytes == y.stream_bytes
        })
}

fn bridge_snapshots_equal(a: &BrowserBridgeSnapshot, b: &BrowserBridgeSnapshot) -> bool {
    a.cdp_url == b.cdp_url
        && a.cdp_browser == b.cdp_browser
        && a.cdp_script_ready == b.cdp_script_ready
        && a.extension_dir == b.extension_dir
        && a.extension.connected == b.extension.connected
        && a.extension.bridge_id == b.extension.bridge_id
        && a.extension.browser == b.extension.browser
        && a.extension.extension_version == b.extension.extension_version
        && a.extension.active_gemini_tabs == b.extension.active_gemini_tabs
        && a.extension.detected_model == b.extension.detected_model
        && a.extension.circuit_breaker_until_unix == b.extension.circuit_breaker_until_unix
        && a.extension.circuit_breaker_reason == b.extension.circuit_breaker_reason
        && a.extension.last_browser_task_unix == b.extension.last_browser_task_unix
        && browser_sessions_equal(&a.extension.active_sessions, &b.extension.active_sessions)
}

fn probe_browser_bridge_sync(workspace_root: Option<&Path>) -> BrowserBridgeSnapshot {
    let now_unix = ai_personas::neural::now();
    let extension = match workspace_root.map(browser_bridge_status) {
        Some(ws_status)
            if ws_status.connected || ws_status.circuit_breaker_until_unix > now_unix =>
        {
            ws_status
        }
        Some(ws_status) => {
            let any_status = any_browser_bridge_status();
            if any_status.connected || any_status.circuit_breaker_until_unix > now_unix {
                any_status
            } else {
                ws_status
            }
        }
        None => any_browser_bridge_status(),
    };
    let cdp_url = detect_live_chrome_cdp_url();
    let cdp_browser = cdp_url.as_deref().and_then(probe_chrome_cdp_version);
    let script_root = workspace_root
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));
    let cdp_script_ready = resolve_browser_acp_bridge_script_public(&script_root).is_some();
    let extension_dir = resolve_browser_acp_extension_dir(workspace_root);
    BrowserBridgeSnapshot {
        extension,
        cdp_url,
        cdp_browser,
        cdp_script_ready,
        extension_dir,
    }
}

pub fn read_workspace_workcell_snapshot(
    workspace_root: &Path,
) -> (Vec<DelegatedTaskRow>, Vec<DelegatedConsultationRow>) {
    let (tasks, consultations, _) = read_workspace_runtime_snapshot(workspace_root);
    (tasks, consultations)
}

pub fn read_workspace_runtime_snapshot(
    workspace_root: &Path,
) -> (
    Vec<DelegatedTaskRow>,
    Vec<DelegatedConsultationRow>,
    Vec<EvolutionProposal>,
) {
    let Ok(db) = crate::desktop::sqlite_ro::open_readonly_db(&workspace_root.join("neural.sqlite"))
    else {
        return (Vec::new(), Vec::new(), Vec::new());
    };
    let Ok(_read_tx) = crate::desktop::sqlite_ro::ReadTxGuard::begin(&db) else {
        return (Vec::new(), Vec::new(), Vec::new());
    };
    let format_ok = db
        .prepare_cached("SELECT value FROM metadata WHERE key='format'")
        .ok()
        .and_then(|mut stmt| stmt.query_row([], |row| row.get::<_, String>(0)).ok())
        .is_some_and(|fmt| fmt == "neural-runtime-v3");
    if !format_ok {
        return (Vec::new(), Vec::new(), Vec::new());
    }
    let evolution_proposals = list_proposals(&db, None).unwrap_or_default();
    let Ok(payload) = list_tasks_and_consultations(&db, None) else {
        return (Vec::new(), Vec::new(), evolution_proposals);
    };
    let has_model_cols = Store::delegated_tasks_has_model_columns(&db);
    let has_exec_cols = Store::delegated_tasks_has_execution_columns(&db);
    let tasks = payload["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| {
            let task_id = v["task_id"].as_str()?.to_owned();
            let status = v["status"].as_str().unwrap_or_default().to_owned();
            let updated = v["updated"].as_i64().unwrap_or(0);
            let mut effective_model = non_empty_str(v["effective_model"].as_str())
                .or_else(|| non_empty_str(v["model"].as_str()))
                .or_else(|| non_empty_str(v["requested_model"].as_str()));
            let mut effective_model_name = non_empty_str(v["effective_model_name"].as_str());
            let mut execution_surface = non_empty_str(v["execution_surface"].as_str());
            let mut execution_transport = non_empty_str(v["execution_transport"].as_str());
            let mut failover_reason = non_empty_str(v["failover_reason"].as_str());
            // Only query SQLite fallback when model or execution metadata is actually missing
            // (never merely because a normal non-failover task has `failover_reason == None`).
            if effective_model.is_none()
                || effective_model_name.is_none()
                || execution_surface.is_none()
                || execution_transport.is_none()
            {
                let resolved = resolve_task_fields_from_sqlite(
                    &db,
                    has_model_cols,
                    has_exec_cols,
                    &task_id,
                );
                if effective_model.is_none() {
                    effective_model = resolved.model;
                }
                if effective_model_name.is_none() {
                    effective_model_name = resolved.model_name;
                }
                if execution_surface.is_none() {
                    execution_surface = resolved.execution_surface;
                }
                if execution_transport.is_none() {
                    execution_transport = resolved.execution_transport;
                }
                if failover_reason.is_none() {
                    failover_reason = resolved.failover_reason;
                }
            }
            if matches!(
                status.as_str(),
                "queued" | "running" | "waiting_consultation"
            ) || execution_surface.is_none()
                || execution_transport.is_none()
            {
                if let Some(live_wc) =
                    ai_personas::neural::live::read_workcell(workspace_root, &task_id)
                {
                    let live_newer = live_wc.observed_at >= updated;
                    if let Some(m) = non_empty_str(live_wc.workcell_model.as_deref()) {
                        if effective_model.is_none() || live_newer {
                            effective_model = Some(m);
                        }
                    }
                    if let Some(name) = non_empty_str(live_wc.workcell_model_name.as_deref()) {
                        if effective_model_name.is_none() || live_newer {
                            effective_model_name = Some(name);
                        }
                    }
                    if let Some(es) = non_empty_str(live_wc.workcell_execution_surface.as_deref()) {
                        if execution_surface.is_none() || live_newer {
                            execution_surface = Some(es);
                        }
                    }
                    if let Some(et) =
                        non_empty_str(live_wc.workcell_execution_transport.as_deref())
                    {
                        if execution_transport.is_none() || live_newer {
                            execution_transport = Some(et);
                        }
                    }
                    if let Some(fr) = non_empty_str(live_wc.workcell_failover_reason.as_deref()) {
                        if failover_reason.is_none() || live_newer {
                            failover_reason = Some(fr);
                        }
                    }
                }
            }
            Some(DelegatedTaskRow {
                task_id,
                work: v["work"].as_str().unwrap_or_default().to_owned(),
                actor: v["actor"].as_str().unwrap_or_default().to_owned(),
                surface: v["surface"].as_str().unwrap_or_default().to_owned(),
                execution_surface,
                execution_transport,
                failover_reason,
                status,
                brief: v["brief"].as_str().map(str::to_owned),
                updated,
                lease_expires_at: v["lease_expires_at"].as_i64().unwrap_or(0),
                effective_model,
                effective_model_name,
            })
        })
        .collect();
    let consultations = payload["consultations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| {
            Some(DelegatedConsultationRow {
                consultation_id: v["consultation_id"].as_str()?.to_owned(),
                task_id: v["task_id"].as_str().unwrap_or_default().to_owned(),
                work: v["work"].as_str().unwrap_or_default().to_owned(),
                target_actor: v["target_actor"].as_str().unwrap_or_default().to_owned(),
                status: v["effective_status"]
                    .as_str()
                    .or_else(|| v["status"].as_str())
                    .unwrap_or_default()
                    .to_owned(),
                question: v["question"].as_str().map(str::to_owned),
                reply: v["reply"].as_str().map(str::to_owned),
                expires_at: v["expires_at"].as_i64().unwrap_or(0),
            })
        })
        .collect();
    (tasks, consultations, evolution_proposals)
}

pub fn probe_entitlements_sync(
    mcp_port: u16,
    lease_token: &str,
    discovery_report: DiscoveredSubscriptionsReport,
) -> EntitlementProbeSummary {
    let colab = match load_live_colab_state() {
        Some(s) => ColabProbeStatus {
            active: true,
            session_name: Some(s.colab_session_name),
            endpoint_base: Some(s.endpoint_base),
            model_id: Some(s.model_id),
            accelerator: Some(format!("{:?}", s.accelerator)),
        },
        None => ColabProbeStatus::default(),
    };
    let auth_oauth = probe_auth(None, ColabAuthMode::OAuth2);
    let google_oauth_signed_in = auth_oauth.is_signed_in();
    let google_oauth_email = auth_oauth.email().map(str::to_owned);
    let local_llm = match load_live_server_state() {
        Some(s) => LocalLlmProbeStatus {
            active: true,
            endpoint_base: Some(s.endpoint_base),
            model_id: Some(s.model_id),
        },
        None => LocalLlmProbeStatus::default(),
    };
    let acp_agents = scan_installed_acp_agents();
    let agy_remaining_fraction = if acp_agents.iter().any(|a| a.id == "antigravity" && a.installed)
    {
        probe_antigravity_usage_zero_token()
            .ok()
            .and_then(|s| s.remaining_fraction)
    } else {
        None
    };
    let detected_credit_keys = [
        ("GEMINI_API_KEY", "google"),
        ("GOOGLE_API_KEY", "google"),
        ("OPENAI_API_KEY", "openai"),
        ("ANTHROPIC_API_KEY", "anthropic"),
        ("OPENROUTER_API_KEY", "openrouter"),
    ]
    .into_iter()
    .map(|(env_var, vendor)| DetectedCreditKey {
        env_var: env_var.to_owned(),
        vendor: vendor.to_owned(),
        present: std::env::var(env_var).is_ok_and(|v| !v.trim().is_empty()),
    })
    .collect();
    let tunnel = detect_tunnel_backends();
    let cfg = build_loopback_mcp_config(mcp_port, lease_token);
    let snippet = serde_json::to_string_pretty(&cfg).unwrap_or_else(|_| cfg.to_string());

    EntitlementProbeSummary {
        colab,
        google_oauth_email,
        google_oauth_signed_in,
        local_llm,
        acp_agents,
        agy_remaining_fraction,
        detected_credit_keys,
        tunnel,
        mcp_gateway_url: format!("http://127.0.0.1:{mcp_port}/mcp"),
        workcell_companion_url: format!("http://127.0.0.1:{mcp_port}/workcell"),
        mcp_pairing_snippet: snippet,
        discovery_report,
        probed_unix: ai_personas::fabric::now_unix_secs(),
    }
}

fn acp_pref_slug(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "antigravity" | "agy" | "antigravity_acp" => "antigravity".to_owned(),
        "gemini_cli" | "gemini-cli" | "gemini_acp" | "gemini-acp" => "gemini_cli".to_owned(),
        "opencode" | "opencode_acp" | "opencode-acp" => "opencode".to_owned(),
        "claude" | "claude_code" | "claude_acp" | "claude_subscription" => {
            "claude_subscription".to_owned()
        }
        // CRITICAL: Always map Codex ACP to "codex_acp" (never "codex" or "chatgpt_codex_responses")
        // so ChatGPT/Codex DirectWire stays strictly isolated.
        "codex" | "codex_acp" | "codex-acp" => "codex_acp".to_owned(),
        other => other.to_owned(),
    }
}

fn canonical_acp_agent_id(surface: &str) -> Option<&'static str> {
    match surface.trim().to_ascii_lowercase().as_str() {
        "antigravity" | "agy" | "antigravity_acp" => Some("antigravity"),
        "gemini_cli" | "gemini-cli" | "gemini_acp" | "gemini-acp" => Some("gemini_cli"),
        "opencode" | "opencode_acp" | "opencode-acp" => Some("opencode"),
        "claude" | "claude_code" | "claude_acp" | "claude_subscription" => Some("claude"),
        "codex" | "codex_acp" | "codex-acp" => Some("codex"),
        _ => None,
    }
}

fn pool_matches_acp_pref(pool_surface: &str, pref_slug: &str) -> bool {
    let norm = pool_surface.trim().to_ascii_lowercase();
    match pref_slug {
        "antigravity" => norm == "antigravity",
        "gemini_cli" => matches!(norm.as_str(), "gemini_cli" | "gemini-cli"),
        "opencode" => norm == "opencode",
        "claude_subscription" => matches!(norm.as_str(), "claude_subscription" | "claude"),
        // CRITICAL: Strictly match "codex_acp" only — never "chatgpt_codex_responses".
        "codex_acp" => matches!(norm.as_str(), "codex_acp" | "codex-acp"),
        other => norm == other,
    }
}

fn acp_short_name(agent: &AcpAgentDescriptor) -> String {
    match agent.id.as_str() {
        "antigravity" => "Antigravity".to_owned(),
        "gemini_cli" => "Gemini CLI".to_owned(),
        "opencode" => "OpenCode".to_owned(),
        "claude" => "Claude".to_owned(),
        "codex" => "Codex ACP".to_owned(),
        _ => agent.display_name.clone(),
    }
}

fn is_gemini_web_surface(surface: &str) -> bool {
    matches!(
        surface.trim().to_ascii_lowercase().as_str(),
        "gemini_web_tasks" | "gemini_web_chat" | "gemini_web_notebook" | "gemini_web_agent"
    )
}

#[derive(Clone, Debug)]
struct AcpModelChoice {
    id: String,
    name: Option<String>,
    description: Option<String>,
}

impl AcpModelChoice {
    fn display_label(&self) -> &str {
        self.name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.id.as_str())
    }
}

fn collect_acp_model_choices(
    state: &StudioFabricState,
    agent_id: &str,
    pref_slug: &str,
) -> Vec<AcpModelChoice> {
    let mut out: Vec<AcpModelChoice> = Vec::new();
    let mut push_unique = |id: &str, name: Option<String>, description: Option<String>| {
        let trimmed = id.trim();
        if trimmed.is_empty() {
            return;
        }
        if let Some(existing) = out.iter_mut().find(|c| c.id.eq_ignore_ascii_case(trimmed)) {
            if existing.name.is_none() && name.is_some() {
                existing.name = name;
            }
            if existing.description.is_none() && description.is_some() {
                existing.description = description;
            }
            return;
        }
        out.push(AcpModelChoice {
            id: trimmed.to_owned(),
            name: name.filter(|s| !s.trim().is_empty()),
            description: description.filter(|s| !s.trim().is_empty()),
        });
    };

    if let Some(probe) = state.acp_probes.get(agent_id) {
        for m in &probe.available {
            push_unique(&m.id, m.name.clone(), m.description.clone());
        }
        if let Some(cur) = probe.current_model_id.as_deref() {
            let name = probe.display_name_for(cur);
            push_unique(cur, name, None);
        }
    }

    if let Some(ent) = &state.entitlements {
        for sub in &ent.discovery_report.subscriptions {
            if pool_matches_acp_pref(sub.surface.surface_slug(), pref_slug) {
                if let Some(dm) = sub.default_model.as_deref() {
                    push_unique(dm, None, None);
                }
                for m in &sub.models {
                    push_unique(m, None, None);
                }
            }
        }
    }

    for pool in &state.pools {
        if pool_matches_acp_pref(&pool.surface, pref_slug) {
            if let Some(dm) = pool.default_model.as_deref() {
                push_unique(dm, None, None);
            }
        }
    }

    if let Some(Some(sel)) = state.acp_model_overrides.get(pref_slug) {
        push_unique(sel, None, None);
    }

    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum QuotaTone {
    Good,
    Warn,
    Critical,
}

impl QuotaTone {
    fn color(self, p: &theme::Palette) -> Color32 {
        match self {
            Self::Good => p.teal,
            Self::Warn => p.amber,
            Self::Critical => p.coral,
        }
    }
}

struct QuotaBadgeInfo {
    label: String,
    tooltip: String,
    tone: QuotaTone,
}

fn health_severity_rank(h: &PoolHealthState) -> u8 {
    match h {
        PoolHealthState::Healthy => 0,
        PoolHealthState::Disconnected { .. } => 1,
        PoolHealthState::Cooldown { .. } => 2,
        PoolHealthState::RateLimited { .. } => 3,
        PoolHealthState::Unauthenticated => 4,
        PoolHealthState::Exhausted { .. } => 5,
        PoolHealthState::CircuitOpen { .. } => 6,
    }
}

fn summarize_quota_windows(
    windows: &[&QuotaWindow],
    extra_fraction: Option<f64>,
    compact: bool,
) -> Option<QuotaBadgeInfo> {
    summarize_quota_windows_at(
        windows,
        extra_fraction,
        compact,
        ai_personas::fabric::now_unix_secs(),
    )
}

fn summarize_quota_windows_at(
    windows: &[&QuotaWindow],
    extra_fraction: Option<f64>,
    compact: bool,
    now_unix: u64,
) -> Option<QuotaBadgeInfo> {
    let mut min_headroom: Option<f64> = extra_fraction.filter(|f| f.is_finite());
    let mut worst_health: Option<&PoolHealthState> = None;

    for w in windows {
        if w.headroom.is_finite() {
            let h = w.headroom.clamp(0.0, 1.0);
            min_headroom = Some(match min_headroom {
                Some(prev) => prev.min(h),
                None => h,
            });
        }
        if !w.health.is_routable_at(now_unix) {
            let replace = match worst_health {
                None => true,
                Some(prev) => health_severity_rank(&w.health) >= health_severity_rank(prev),
            };
            if replace {
                worst_health = Some(&w.health);
            }
        }
    }

    if let Some(health) = worst_health {
        let pct_str = min_headroom
            .map(|h| format!("{:.0}%", (h.clamp(0.0, 1.0) * 100.0).round()))
            .unwrap_or_default();
        return Some(match health {
            PoolHealthState::CircuitOpen {
                reset_at_unix,
                trip_count,
                requires_manual_reset,
                reason,
                ..
            } => {
                let rem = (*reset_at_unix > now_unix).then(|| {
                    format_cooldown_remaining(reset_at_unix.saturating_sub(now_unix) as i64)
                });
                let label = if *requires_manual_reset {
                    if compact {
                        "Breaker · reset".to_owned()
                    } else {
                        "Circuit open · manual reset".to_owned()
                    }
                } else if let Some(ref r) = rem {
                    format!("Breaker · {r}")
                } else {
                    "Breaker open".to_owned()
                };
                let mut tip = if reason.trim().is_empty() {
                    format!("Circuit breaker tripped ({trip_count}×).")
                } else {
                    format!("Circuit breaker tripped ({trip_count}×): {reason}")
                };
                if let Some(ref r) = rem {
                    tip.push_str(&format!("\nCooldown remaining: {r}."));
                }
                if *requires_manual_reset {
                    tip.push_str("\nManual reset required after resolving the upstream check.");
                }
                QuotaBadgeInfo {
                    label,
                    tooltip: tip,
                    tone: QuotaTone::Critical,
                }
            }
            PoolHealthState::Cooldown {
                reset_at_unix,
                reason,
            } => {
                let rem = (*reset_at_unix > now_unix).then(|| {
                    format_cooldown_remaining(reset_at_unix.saturating_sub(now_unix) as i64)
                });
                let label = match &rem {
                    Some(r) => format!("Cooldown {r}"),
                    None => "Cooldown".to_owned(),
                };
                let mut tip = if reason.trim().is_empty() {
                    "Surface in pacing cooldown.".to_owned()
                } else {
                    format!("Surface cooldown: {reason}")
                };
                if let Some(ref r) = rem {
                    tip.push_str(&format!(" ({r} remaining)"));
                }
                QuotaBadgeInfo {
                    label,
                    tooltip: tip,
                    tone: QuotaTone::Warn,
                }
            }
            PoolHealthState::Exhausted { .. } => QuotaBadgeInfo {
                label: if pct_str.is_empty() {
                    "Exhausted".to_owned()
                } else {
                    format!("{pct_str} · exhausted")
                },
                tooltip: "Quota window exhausted; waiting for reset.".to_owned(),
                tone: QuotaTone::Critical,
            },
            PoolHealthState::RateLimited { .. } => QuotaBadgeInfo {
                label: if pct_str.is_empty() {
                    "Rate limited".to_owned()
                } else {
                    format!("{pct_str} · limited")
                },
                tooltip: "Temporarily rate-limited; cooling down.".to_owned(),
                tone: QuotaTone::Warn,
            },
            PoolHealthState::Unauthenticated => QuotaBadgeInfo {
                label: "Unauth".to_owned(),
                tooltip: "Authentication required for this pool.".to_owned(),
                tone: QuotaTone::Critical,
            },
            PoolHealthState::Disconnected { reason, .. } => QuotaBadgeInfo {
                label: "Offline".to_owned(),
                tooltip: format!("Pool disconnected: {reason}"),
                tone: QuotaTone::Warn,
            },
            PoolHealthState::Healthy => unreachable!(),
        });
    }

    let frac = min_headroom?.clamp(0.0, 1.0);
    let pct = (frac * 100.0).round();
    let tone = if pct >= 50.0 {
        QuotaTone::Good
    } else if pct >= 20.0 {
        QuotaTone::Warn
    } else {
        QuotaTone::Critical
    };
    let label = if compact {
        format!("{pct:.0}%")
    } else {
        format!("{pct:.0}% quota")
    };
    Some(QuotaBadgeInfo {
        label,
        tooltip: format!("Live quota headroom: {pct:.0}% remaining"),
        tone,
    })
}

fn quota_info_for_acp_agent(
    state: &StudioFabricState,
    agent_id: &str,
    pref_slug: &str,
    compact: bool,
) -> Option<QuotaBadgeInfo> {
    let matching: Vec<&QuotaWindow> = state
        .quota_windows
        .iter()
        .filter(|w| pool_matches_acp_pref(w.pool_id.surface(), pref_slug))
        .collect();
    let extra = if agent_id == "antigravity" {
        state
            .entitlements
            .as_ref()
            .and_then(|e| e.agy_remaining_fraction)
    } else {
        None
    };
    summarize_quota_windows(&matching, extra, compact)
}

fn quota_info_for_pool(
    state: &StudioFabricState,
    pool_id: &QuotaPoolId,
    surface: &str,
) -> Option<QuotaBadgeInfo> {
    let exact: Vec<&QuotaWindow> = state
        .quota_windows
        .iter()
        .filter(|w| &w.pool_id == pool_id)
        .collect();
    let matching = if !exact.is_empty() {
        exact
    } else {
        state
            .quota_windows
            .iter()
            .filter(|w| w.pool_id.surface().eq_ignore_ascii_case(surface))
            .collect()
    };
    let extra = if surface.eq_ignore_ascii_case("antigravity") {
        state
            .entitlements
            .as_ref()
            .and_then(|e| e.agy_remaining_fraction)
    } else {
        None
    };
    summarize_quota_windows(&matching, extra, false)
}

fn task_model_badge(
    task: &DelegatedTaskRow,
    acp_probes: &BTreeMap<String, AcpSessionModels>,
) -> Option<(String, String)> {
    let raw_id = non_empty_str(task.effective_model.as_deref());
    let raw_name = non_empty_str(task.effective_model_name.as_deref()).or_else(|| {
        let id = raw_id.as_deref()?;
        let agent_id = canonical_acp_agent_id(task.effective_execution_surface())?;
        acp_probes.get(agent_id)?.display_name_for(id)
    });
    match (raw_name, raw_id) {
        (Some(name), Some(id)) => {
            let badge = design::short_model_badge(&name);
            let hover = if name.eq_ignore_ascii_case(&id) {
                format!("Resolved model: {name}")
            } else {
                format!("Resolved model: {name} ({id})")
            };
            Some((badge, hover))
        }
        (Some(name), None) => Some((
            design::short_model_badge(&name),
            format!("Resolved model: {name}"),
        )),
        (None, Some(id)) => Some((
            design::short_model_badge(&id),
            format!("Resolved model: {id}"),
        )),
        (None, None) => None,
    }
}

fn compact_studio_btn(
    ui: &mut egui::Ui,
    p: &theme::Palette,
    label: &str,
    tone: Option<Color32>,
) -> egui::Response {
    let enabled = ui.is_enabled();
    let (fill, hover_fill, stroke_col, ink) = if !enabled {
        (p.header, p.header, p.hairline, p.muted)
    } else if let Some(c) = tone {
        let f = p.wash(c);
        let hf = p
            .panel
            .lerp_to_gamma(c, if p.dark { 0.24_f32 } else { 0.15_f32 });
        (f, hf, p.border_for(c), p.ink_on(c, f))
    } else {
        (p.panel, p.hover, p.hairline, p.text)
    };
    ui.scope(|ui| {
        ui.spacing_mut().button_padding = egui::vec2(7.0_f32, 2.5_f32);
        let w = &mut ui.visuals_mut().widgets;
        w.inactive.weak_bg_fill = fill;
        w.inactive.bg_fill = fill;
        w.inactive.bg_stroke = egui::Stroke::new(0.85_f32, stroke_col);
        w.inactive.fg_stroke = egui::Stroke::new(1.0_f32, ink);
        w.hovered.weak_bg_fill = hover_fill;
        w.hovered.bg_fill = hover_fill;
        w.hovered.bg_stroke = egui::Stroke::new(1.0_f32, p.border);
        w.hovered.fg_stroke = egui::Stroke::new(1.0_f32, ink);
        w.active.weak_bg_fill = p.selection;
        w.active.bg_fill = p.selection;
        w.active.bg_stroke = egui::Stroke::new(1.0_f32, p.border);
        w.active.fg_stroke = egui::Stroke::new(1.0_f32, ink);
        let resp = ui.add(
            egui::Button::new(design::medium(label, theme::CAPTION_TEXT).color(ink))
                .small()
                .wrap_mode(egui::TextWrapMode::Extend),
        );
        if enabled {
            resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        } else {
            resp
        }
    })
    .inner
}

struct CompactPillOption<'a, T> {
    value: T,
    label: &'a str,
    tone: Color32,
    hover_tip: &'a str,
}

fn render_compact_pill_group<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    p: &theme::Palette,
    id_salt: impl std::hash::Hash,
    current: &mut T,
    options: &[CompactPillOption<'_, T>],
) -> bool {
    let rail_fill = if p.dark { p.plinth } else { p.header };
    let pad_x = 7.0_f32;
    let pad_y = 2.5_f32;
    let mut changed = false;

    ui.push_id(id_salt, |ui| {
        egui::Frame::new()
            .fill(rail_fill)
            .stroke(egui::Stroke::new(0.85_f32, p.hairline))
            .corner_radius(theme::RADIUS_SM)
            .inner_margin(egui::Margin::same(2))
            .show(ui, |ui| {
                ui.spacing_mut().interact_size.y = 20.0_f32;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(2.0_f32, 2.0_f32);

                    let mut slots: Vec<(egui::Rect, egui::Response, &CompactPillOption<'_, T>)> =
                        Vec::with_capacity(options.len());
                    for opt in options {
                        let measure = egui::WidgetText::from(design::semibold(
                            opt.label,
                            theme::CAPTION_TEXT,
                        ))
                        .into_galley(
                            ui,
                            Some(egui::TextWrapMode::Extend),
                            f32::INFINITY,
                            egui::FontSelection::Default,
                        );
                        let desired = egui::vec2(
                            (measure.size().x + pad_x * 2.0_f32).ceil(),
                            (measure.size().y + pad_y * 2.0_f32)
                                .max(20.0_f32)
                                .ceil(),
                        );
                        let (rect, resp) =
                            ui.allocate_exact_size(desired, egui::Sense::click());
                        let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                        if resp.clicked() && *current != opt.value {
                            *current = opt.value;
                            changed = true;
                        }
                        slots.push((rect, resp, opt));
                    }

                    let is_enabled = ui.is_enabled();
                    for (rect, resp, opt) in slots {
                        let active = *current == opt.value;
                        let hovered = resp.hovered();
                        let focused = resp.has_focus();
                        let (fill, stroke, ink) = if active {
                            let f = p.wash(opt.tone);
                            let ink = p.ink_on(opt.tone, f);
                            (f, egui::Stroke::new(0.85_f32, p.border_for(opt.tone)), ink)
                        } else if hovered {
                            (p.hover.gamma_multiply(0.78_f32), egui::Stroke::NONE, p.text)
                        } else {
                            (Color32::TRANSPARENT, egui::Stroke::NONE, p.muted)
                        };

                        if ui.is_rect_visible(rect) {
                            let galley = egui::WidgetText::from(if active {
                                design::semibold(opt.label, theme::CAPTION_TEXT).color(ink)
                            } else {
                                design::medium(opt.label, theme::CAPTION_TEXT).color(ink)
                            })
                            .into_galley(
                                ui,
                                Some(egui::TextWrapMode::Extend),
                                f32::INFINITY,
                                egui::FontSelection::Default,
                            );
                            let painter = ui.painter();
                            if fill != Color32::TRANSPARENT {
                                painter.rect_filled(rect, theme::RADIUS_XS, fill);
                            }
                            let final_stroke = if focused {
                                egui::Stroke::new(1.1_f32, p.ink(opt.tone))
                            } else {
                                stroke
                            };
                            if final_stroke != egui::Stroke::NONE {
                                painter.rect_stroke(
                                    rect,
                                    theme::RADIUS_XS,
                                    final_stroke,
                                    egui::StrokeKind::Inside,
                                );
                            }
                            let pos = egui::pos2(
                                rect.center().x - galley.size().x * 0.5_f32,
                                rect.center().y - galley.size().y * 0.5_f32,
                            );
                            painter.galley(pos, galley, ink);
                        }

                        resp.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::SelectableLabel,
                                is_enabled,
                                active,
                                opt.label,
                            )
                        });
                        if !opt.hover_tip.is_empty() {
                            let _ = resp.on_hover_text(opt.hover_tip);
                        }
                    }
                });
            });
    });

    changed
}

#[allow(clippy::too_many_arguments)]
fn render_acp_model_combo(
    ui: &mut egui::Ui,
    p: &theme::Palette,
    combo_id: egui::Id,
    combo_w: f32,
    pref_slug: &str,
    choices: &[AcpModelChoice],
    active_model_id: Option<&str>,
    active_model_display: Option<&str>,
    has_explicit_override: bool,
    probe_default: Option<&str>,
    pending_models: &mut Vec<(String, Option<String>)>,
) {
    let selected_text = active_model_display
        .map(design::short_model_badge)
        .unwrap_or_else(|| "Model…".to_owned());
    egui::ComboBox::from_id_salt(combo_id)
        .width(combo_w)
        .truncate()
        .selected_text(
            RichText::new(&selected_text)
                .size(theme::CAPTION_TEXT)
                .color(p.text),
        )
        .show_ui(ui, |ui| {
            if has_explicit_override || choices.len() > 1 {
                let auto_label = match probe_default {
                    Some(def) => format!("Auto (CLI default · {})", design::short_model_badge(def)),
                    None => "Auto (CLI default)".to_owned(),
                };
                let is_auto = !has_explicit_override;
                if ui.selectable_label(is_auto, auto_label).clicked() && !is_auto {
                    pending_models.push((pref_slug.to_owned(), None));
                }
                ui.separator();
            }
            for choice in choices {
                let is_sel = active_model_id
                    .is_some_and(|cur| cur.eq_ignore_ascii_case(&choice.id));
                let mut item = ui.selectable_label(is_sel, choice.display_label());
                if let Some(desc) = &choice.description {
                    item = item.on_hover_text(format!("{}\n{}", choice.id, desc));
                } else if !choice.display_label().eq_ignore_ascii_case(&choice.id) {
                    item = item.on_hover_text(&choice.id);
                }
                if item.clicked() && !is_sel {
                    pending_models.push((pref_slug.to_owned(), Some(choice.id.clone())));
                }
            }
        });
}

/// Reusable ACP specialist agent roster with per-agent enable toggles, live quota headroom,
/// zero-token model probing, and per-agent default model selection.
pub fn render_acp_agents_section(
    ui: &mut egui::Ui,
    p: &crate::desktop::theme::Palette,
    state: &mut FabricUiState,
    compact: bool,
) {
    state.bind_repaint_ctx(ui.ctx());
    if state.poll() {
        ui.ctx().request_repaint();
    }
    if state.entitlements.is_none() && !state.probing && state.last_error.is_none() {
        state.refresh_async();
    }
    if state.probing || state.probing_acp {
        ui.ctx()
            .request_repaint_after(design::calm_animation_interval(120));
    }

    let agents = state.acp_agents_snapshot();
    let ready_count = agents
        .iter()
        .filter(|a| {
            a.installed
                && (a.id != "codex"
                    || matches!(
                        a.transport,
                        AcpTransport::StdioAcp | AcpTransport::CodexAppServer
                    ))
        })
        .count();
    let has_probeable_stdio = agents.iter().any(|a| {
        a.installed
            && matches!(
                a.transport,
                AcpTransport::StdioAcp | AcpTransport::CodexAppServer
            )
    });

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 7.0_f32;
        ui.label(design::caption("ACP SPECIALIST AGENTS", p.muted));
        design::pill_tag(
            ui,
            &format!("{ready_count}/{} ready", agents.len()),
            if ready_count > 0 { p.teal } else { p.muted },
            true,
            ready_count > 0,
        );
        design::action_at_right(ui, |ui| {
            let btn_label = if state.probing_acp {
                "Probing…"
            } else {
                "Probe ACP models"
            };
            let btn = ui
                .add_enabled_ui(has_probeable_stdio && !state.probing_acp, |ui| {
                    compact_studio_btn(
                        ui,
                        p,
                        btn_label,
                        if state.probing_acp {
                            None
                        } else {
                            Some(p.accent)
                        },
                    )
                })
                .inner
                .on_hover_text(
                    "Live-discover available models from every installed ACP CLI (zero LLM tokens)",
                )
                .on_disabled_hover_text(if state.probing_acp {
                    "Probing installed ACP CLIs…"
                } else {
                    "Install an ACP CLI (agy, gemini, opencode, or codex-acp) to probe models."
                });
            if btn.clicked() {
                state.probe_acp_models_async();
                ui.ctx().request_repaint();
            }
            if state.probing_acp {
                design::inline_calm_spinner(ui, 12.0_f32, p.accent);
            }
        });
    });

    ui.add_space(if compact { 4.0_f32 } else { 6.0_f32 });

    let row_avail_w = ui.available_width();
    let show_combo = !compact || row_avail_w >= 420.0_f32;
    let combo_w = if compact { 146.0_f32 } else { 184.0_f32 };
    let name_size = if compact {
        theme::SMALL_TEXT
    } else {
        theme::BODY_TEXT
    };

    let mut pending_toggles: Vec<(String, bool)> = Vec::new();
    let mut pending_models: Vec<(String, Option<String>)> = Vec::new();

    for (idx, agent) in agents.iter().enumerate() {
        if idx > 0 {
            ui.add_space(if compact { 3.0_f32 } else { 5.0_f32 });
        }
        let pref_slug = acp_pref_slug(&agent.id);
        let short_name = acp_short_name(agent);
        let codex_cli_only = agent.id == "codex"
            && agent.installed
            && !matches!(
                agent.transport,
                AcpTransport::StdioAcp | AcpTransport::CodexAppServer
            );
        let acp_ready = agent.installed && !codex_cli_only;

        let matching_pools: Vec<&EnrolledPool> = state
            .pools
            .iter()
            .filter(|pool| pool_matches_acp_pref(&pool.surface, &pref_slug))
            .collect();

        let enabled = if !acp_ready {
            false
        } else if let Some(&ov) = state.acp_enabled_overrides.get(&pref_slug) {
            ov
        } else if !matching_pools.is_empty() {
            matching_pools.iter().any(|pool| pool.enabled)
        } else {
            true
        };

        let (status_label, status_tone, status_dot, status_hover) = if acp_ready {
            (
                "Installed",
                p.green,
                true,
                agent
                    .resolved_path
                    .as_ref()
                    .map(|path| format!("{} · {}", agent.display_name, path.display()))
                    .unwrap_or_else(|| agent.display_name.clone()),
            )
        } else if codex_cli_only {
            (
                "Codex CLI only",
                p.amber,
                false,
                "codex CLI detected; install codex-acp for ACP workcell delegation. ChatGPT/Codex DirectWire remains unaffected."
                    .to_owned(),
            )
        } else {
            (
                "Not installed",
                p.muted,
                false,
                format!("{} not found in PATH", agent.bin),
            )
        };

        let quota_badge = if acp_ready {
            quota_info_for_acp_agent(state, &agent.id, &pref_slug, compact)
        } else {
            None
        };

        let choices = if acp_ready {
            collect_acp_model_choices(state, &agent.id, &pref_slug)
        } else {
            Vec::new()
        };

        let explicit_override = state
            .acp_model_overrides
            .get(&pref_slug)
            .and_then(|o| o.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let pool_default = matching_pools
            .iter()
            .find_map(|pool| non_empty_str(pool.default_model.as_deref()));

        let probe_default = state
            .acp_probes
            .get(&agent.id)
            .and_then(|m| non_empty_str(m.current_model_id.as_deref()));

        let active_model_id = explicit_override
            .clone()
            .or(pool_default)
            .or(probe_default.clone())
            .or_else(|| choices.first().map(|c| c.id.clone()));

        let active_model_display = active_model_id.as_deref().map(|id| {
            choices
                .iter()
                .find(|c| c.id.eq_ignore_ascii_case(id))
                .map(|c| c.display_label().to_owned())
                .unwrap_or_else(|| id.to_owned())
        });

        let row_stroke = if acp_ready && enabled {
            egui::Stroke::new(0.85_f32, p.border_for(p.teal))
        } else {
            egui::Stroke::new(0.85_f32, p.hairline)
        };
        let row_margin = if compact {
            egui::Margin::symmetric(8, 5)
        } else {
            egui::Margin::symmetric(10, 7)
        };

        egui::Frame::new()
            .fill(p.panel)
            .stroke(row_stroke)
            .corner_radius(theme::RADIUS_SM)
            .inner_margin(row_margin)
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 7.0_f32;
                    ui.spacing_mut().item_spacing.y = 4.0_f32;

                    if acp_ready {
                        let mut checked = enabled;
                        let resp = ui
                            .checkbox(
                                &mut checked,
                                design::semibold(&short_name, name_size).color(p.text),
                            )
                            .on_hover_text(&status_hover);
                        if resp.changed() {
                            pending_toggles.push((pref_slug.clone(), checked));
                        }
                    } else {
                        let mut checked = false;
                        ui.add_enabled(
                            false,
                            egui::Checkbox::new(
                                &mut checked,
                                design::semibold(&short_name, name_size).color(p.muted),
                            ),
                        )
                        .on_disabled_hover_text(&status_hover);
                    }

                    design::pill_tag(ui, status_label, status_tone, true, status_dot)
                        .on_hover_text(&status_hover);

                    if let Some(q) = &quota_badge {
                        design::pill_tag(ui, &q.label, q.tone.color(p), true, false)
                            .on_hover_text(&q.tooltip);
                    }

                    if acp_ready {
                        let safety_key = PoolSurfaceKind::canonical_preference_slug(&pref_slug);
                        if let Some(safety) = state.surface_safety.get(&safety_key) {
                            let primary_pool = matching_pools
                                .iter()
                                .copied()
                                .find(|pl| {
                                    pl.enabled
                                        && pl
                                            .plan_slug
                                            .as_deref()
                                            .and_then(parse_plan_tier_label)
                                            .is_some()
                                })
                                .or_else(|| matching_pools.iter().copied().find(|pl| pl.enabled))
                                .or_else(|| matching_pools.first().copied());
                            render_surface_safety_pills(
                                ui,
                                p,
                                primary_pool,
                                safety,
                                state.detected_browser_plan,
                                state.bridge.extension.detected_model.as_deref(),
                                compact,
                            );
                        }
                    }

                    if let (Some(id), Some(display)) =
                        (active_model_id.as_deref(), active_model_display.as_deref())
                    {
                        let badge = design::short_model_badge(display);
                        let hover = if display.eq_ignore_ascii_case(id) {
                            format!("Active model: {display}")
                        } else {
                            format!("Active model: {display} ({id})")
                        };
                        design::pill_tag(ui, &badge, p.teal, true, false).on_hover_text(hover);
                    }

                    if compact && acp_ready && show_combo && !choices.is_empty() {
                        let combo_id = ui.id().with(("acp-agent-model", true, agent.id.as_str()));
                        render_acp_model_combo(
                            ui,
                            p,
                            combo_id,
                            combo_w,
                            &pref_slug,
                            &choices,
                            active_model_id.as_deref(),
                            active_model_display.as_deref(),
                            explicit_override.is_some(),
                            probe_default.as_deref(),
                            &mut pending_models,
                        );
                    }
                });

                if !compact && acp_ready && !choices.is_empty() {
                    ui.add_space(4.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        ui.add_space(20.0_f32);
                        ui.spacing_mut().item_spacing.x = 7.0_f32;
                        ui.label(design::caption("MODEL", p.muted));
                        let combo_id = ui.id().with(("acp-agent-model", false, agent.id.as_str()));
                        render_acp_model_combo(
                            ui,
                            p,
                            combo_id,
                            combo_w,
                            &pref_slug,
                            &choices,
                            active_model_id.as_deref(),
                            active_model_display.as_deref(),
                            explicit_override.is_some(),
                            probe_default.as_deref(),
                            &mut pending_models,
                        );
                        let source_hint = if state.acp_probes.contains_key(&agent.id) {
                            format!("{} probed", choices.len())
                        } else {
                            format!("{} known", choices.len())
                        };
                        ui.label(
                            RichText::new(source_hint)
                                .size(theme::CAPTION_TEXT)
                                .color(p.muted),
                        );
                    });
                }
            });
    }

    for (slug, new_enabled) in pending_toggles {
        state.apply_acp_surface_enabled(&slug, new_enabled);
    }
    for (slug, new_model) in pending_models {
        state.apply_acp_surface_default_model(&slug, new_model);
    }
}

fn clip_inline_url(url: &str, max_chars: usize) -> String {
    let trimmed = url.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let prefix: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{prefix}…")
}

fn format_chrome_acp_safeguard_tip(safety: Option<&SurfaceSafetySnapshot>) -> String {
    let env = safety
        .map(|s| s.envelope)
        .unwrap_or_else(|| SurfaceSafetyEnvelope::default_for(PoolSurfaceKind::GeminiWebTasks));
    let tabs = env.max_concurrent_inflight.max(1);
    let tab_word = if tabs == 1 { "tab" } else { "tabs" };
    let spacing_secs = env.min_launch_spacing_ms.div_ceil(1000);
    let mut parts = vec![
        "Human-in-the-loop companion".to_owned(),
        format!("{tabs} {tab_word}"),
        format!(">={spacing_secs}s spacing"),
    ];
    match (env.max_requests_per_hour, env.max_requests_per_day) {
        (Some(rph), Some(rpd)) => parts.push(format!("max {rph}/hr & {rpd}/day")),
        (Some(rph), None) => parts.push(format!("max {rph}/hr")),
        (None, Some(rpd)) => parts.push(format!("max {rpd}/day")),
        (None, None) => {}
    }
    parts.join(" · ")
}

fn format_cooldown_remaining(remaining_secs: i64) -> String {
    let secs = remaining_secs.max(0);
    if secs >= 3600 {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OutdatedExtensionHint {
    pill: String,
    inline: &'static str,
    tooltip: String,
}

fn chrome_acp_outdated_extension_hint(
    status: &BrowserBridgeStatus,
) -> Option<OutdatedExtensionHint> {
    if !status.is_extension_outdated() {
        return None;
    }
    let ver = status
        .extension_version
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown");
    let ver_clean = ver.trim_start_matches(['v', 'V']);
    let expected = EXPECTED_BROWSER_EXTENSION_VERSION;
    let inline =
        "Reload unpacked extension in chrome://extensions to clear stale MV3 Service Worker cache.";
    Some(OutdatedExtensionHint {
        pill: format!("EXT v{ver_clean} → v{expected}"),
        inline,
        tooltip: format!(
            "Connected Chrome ACP Bridge extension reports v{ver_clean}, which is older than expected v{expected}. {inline}"
        ),
    })
}

fn cooldown_repaint_interval(effective_cooldown_until: i64, now_unix: i64) -> Option<Duration> {
    if effective_cooldown_until <= now_unix {
        return None;
    }
    let remaining = effective_cooldown_until - now_unix;
    if remaining >= 3600 {
        // Above 1 hour `format_cooldown_remaining` shows `"{}h {}m"` (no seconds);
        // wake only at the next minute boundary.
        let secs_to_next_minute = (remaining % 60).max(1) as u64;
        Some(Duration::from_secs(secs_to_next_minute))
    } else {
        Some(Duration::from_secs(1))
    }
}

/// Reusable Chrome ACP Bridge telemetry & 1-click launch strip shared by the Fabric panel,
/// workspace onboarding card, and Settings -> Connection dialog.
pub fn render_chrome_acp_bridge_strip(
    ui: &mut egui::Ui,
    p: &theme::Palette,
    state: &mut StudioFabricState,
) {
    state.poll_bridge_reactive(ui.ctx());

    let now_unix = ai_personas::neural::now();
    let now_unix_u64 = now_unix.max(0) as u64;
    let gemini_safety = state.surface_safety.get("gemini_web_tasks").cloned();
    let fabric_breaker_until: i64 = gemini_safety
        .as_ref()
        .and_then(|s| {
            s.circuit_breaker
                .as_ref()
                .map(|cb| cb.reset_at_unix)
                .or(s.reset_at_unix)
        })
        .unwrap_or(0) as i64;
    let fabric_manual_reset = gemini_safety.as_ref().is_some_and(|s| {
        s.circuit_breaker
            .as_ref()
            .is_some_and(|cb| cb.requires_manual_reset)
            || matches!(
                &s.health,
                PoolHealthState::CircuitOpen {
                    requires_manual_reset: true,
                    ..
                }
            )
    });
    let effective_cooldown_until = state
        .bridge
        .extension
        .circuit_breaker_until_unix
        .max(fabric_breaker_until);
    let in_cooldown = effective_cooldown_until > now_unix
        || fabric_manual_reset
        || gemini_safety
            .as_ref()
            .is_some_and(|s| safety_has_active_breaker_or_cooldown(s, now_unix_u64));
    if let Some(interval) = cooldown_repaint_interval(effective_cooldown_until, now_unix) {
        ui.ctx().request_repaint_after(interval);
    }

    let ext_live = state.bridge.extension.connected;
    let cdp_live = state.bridge.cdp_url.is_some();
    let cdp_ready = cdp_live && state.bridge.cdp_script_ready;

    let ext_model_owned = state
        .bridge
        .extension
        .detected_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let ext_model = ext_model_owned.as_deref();
    let ext_tabs = state.bridge.extension.active_gemini_tabs;
    let ext_ver = state
        .bridge
        .extension
        .extension_version
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let ext_browser = state
        .bridge
        .extension
        .browser
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Chrome");
    let cdp_ver = state
        .bridge
        .cdp_browser
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let cdp_url = state
        .bridge
        .cdp_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let cooldown_reason = state
        .bridge
        .extension
        .circuit_breaker_reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let safeguard_tip = format_chrome_acp_safeguard_tip(gemini_safety.as_ref());

    let (br_badge, br_tone, br_dot, mut br_tip): (String, Color32, bool, String) = if in_cooldown {
        let remaining = if effective_cooldown_until > now_unix {
            format_cooldown_remaining(effective_cooldown_until.saturating_sub(now_unix))
        } else {
            "manual reset".to_owned()
        };
        let fabric_reason = gemini_safety
            .as_ref()
            .and_then(|s| s.circuit_breaker.as_ref().map(|cb| cb.reason.as_str()))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let effective_reason = cooldown_reason.or(fabric_reason);
        let is_signin_pause = effective_reason.is_some_and(is_routine_signin_breaker_reason);
        if is_signin_pause {
            let tip = format!(
                "{}\nSign in to Gemini in Chrome — Persona Studio will detect sign-in and connect automatically once Gemini loads (or click Reset Cooldown after signing in).",
                effective_reason.unwrap_or("Awaiting Google sign-in in Chrome")
            );
            (
                "CHROME ACP · SIGN IN TO GEMINI".to_owned(),
                p.amber,
                true,
                tip,
            )
        } else {
            let tip = match effective_reason {
                Some(reason) => format!(
                    "{reason}\nAutomated browser dispatch paused ({remaining} remaining). Resolve manually in Chrome, then click Reset Cooldown."
                ),
                None => format!(
                    "Google unusual traffic or rate-limit check detected — automated browser dispatch halted ({remaining} remaining). Resolve manually in Chrome, then click Reset Cooldown."
                ),
            };
            (
                format!("CHROME ACP PAUSED · COOLDOWN ({remaining})"),
                p.coral,
                true,
                tip,
            )
        }
    } else {
        match (ext_live, cdp_ready) {
            (true, true) => {
                let mut details = vec![format!("{ext_browser} · {ext_tabs} Gemini tabs")];
                if let Some(m) = ext_model {
                    details.push(format!("model {m}"));
                }
                if let Some(v) = ext_ver {
                    details.push(format!("ext v{v}"));
                }
                if let Some(cv) = cdp_ver {
                    details.push(format!("CDP {cv}"));
                } else if let Some(cu) = cdp_url {
                    details.push(format!("CDP {cu}"));
                }
                (
                    "CHROME ACP · EXT + CDP LIVE".to_owned(),
                    p.teal,
                    true,
                    format!(
                        "Chrome MV3 Extension and CDP bridge are both live ({}). Gemini Browser tasks stream and call MCP live.\n{safeguard_tip}",
                        details.join(" · ")
                    ),
                )
            }
            (true, false) => {
                let mut details = vec![format!("{ext_browser} · {ext_tabs} Gemini tabs")];
                if let Some(m) = ext_model {
                    details.push(format!("model {m}"));
                }
                if let Some(v) = ext_ver {
                    details.push(format!("ext v{v}"));
                }
                (
                    "CHROME ACP · EXT LIVE".to_owned(),
                    p.teal,
                    true,
                    format!(
                        "Chrome MV3 Extension bridge connected ({}). Agents inside Gemini Browser stream and call MCP live.\n{safeguard_tip}",
                        details.join(" · ")
                    ),
                )
            }
            (false, true) => {
                let cdp_desc = match (cdp_ver, cdp_url) {
                    (Some(v), Some(u)) => format!("{v} at {u}"),
                    (Some(v), None) => v.to_owned(),
                    (None, Some(u)) => u.to_owned(),
                    (None, None) => "127.0.0.1:9222".to_owned(),
                };
                (
                    "CHROME ACP · CDP READY".to_owned(),
                    p.teal,
                    true,
                    format!(
                        "Chrome DevTools Protocol bridge ready ({cdp_desc}). Gemini Browser tasks can drive Chrome directly over CDP.\n{safeguard_tip}"
                    ),
                )
            }
            (false, false) => {
                let extra = if let Some(cu) = cdp_url {
                    format!(
                        " Chrome CDP detected at {cu}, but scripts/browser_acp_bridge.py was not found."
                    )
                } else {
                    String::new()
                };
                (
                    "CHROME ACP IDLE".to_owned(),
                    p.amber,
                    false,
                    format!(
                        "No live Chrome ACP Extension or CDP bridge detected.{extra} Click \"Launch ACP Chrome\" or load unpacked `extensions/gemini-acp-bridge` in chrome://extensions. If no browser bridge answers within 60s, Gemini Browser tasks automatically fail over to an installed local ACP CLI."
                    ),
                )
            }
        }
    };

    let outdated_ext_hint = chrome_acp_outdated_extension_hint(&state.bridge.extension);
    if let Some(ref hint) = outdated_ext_hint {
        br_tip.push('\n');
        br_tip.push_str(hint.inline);
    }

    let mut telemetry_parts: Vec<String> = Vec::new();
    if ext_live {
        if let Some(m) = ext_model {
            telemetry_parts.push(design::short_model_badge(m));
        }
        let tab_word = if ext_tabs == 1 { "tab" } else { "tabs" };
        telemetry_parts.push(format!("{ext_tabs} {tab_word}"));
        if let Some(v) = ext_ver {
            telemetry_parts.push(format!("v{v}"));
        }
    }
    if cdp_ready {
        if let Some(cv) = cdp_ver {
            telemetry_parts.push(cv.to_owned());
        } else if let Some(cu) = cdp_url {
            telemetry_parts.push(cu.to_owned());
        }
    }
    let telemetry_summary = telemetry_parts.join(" · ");

    let ext_path_str = state
        .bridge
        .extension_dir
        .as_ref()
        .map(|d| d.display().to_string())
        .unwrap_or_else(|| "extensions/gemini-acp-bridge".to_owned());

    let frame_stroke = if in_cooldown {
        egui::Stroke::new(0.85_f32, p.border_for(p.coral))
    } else if ext_live || cdp_ready {
        egui::Stroke::new(0.85_f32, p.border_for(p.teal))
    } else {
        egui::Stroke::new(0.85_f32, p.hairline)
    };

    egui::Frame::new()
        .fill(p.field)
        .stroke(frame_stroke)
        .corner_radius(theme::RADIUS_SM)
        .inner_margin(egui::Margin::symmetric(9, 6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                ui.spacing_mut().item_spacing.y = 4.0_f32;

                design::pill_tag(ui, &br_badge, br_tone, true, br_dot).on_hover_text(&br_tip);

                if let Some(ref safety) = gemini_safety {
                    let gemini_pool = state
                        .pools
                        .iter()
                        .find(|pl| is_gemini_web_surface(&pl.surface) && pl.enabled)
                        .or_else(|| {
                            state
                                .pools
                                .iter()
                                .find(|pl| is_gemini_web_surface(&pl.surface))
                        });
                    render_surface_safety_pills(
                        ui,
                        p,
                        gemini_pool,
                        safety,
                        state.detected_browser_plan,
                        ext_model,
                        true,
                    );
                }

                if !telemetry_summary.is_empty() {
                    ui.label(
                        RichText::new(&telemetry_summary)
                            .monospace()
                            .size(theme::CAPTION_TEXT)
                            .color(p.muted),
                    )
                    .on_hover_text(&br_tip);
                }

                let launch_tone = if in_cooldown || ext_live || cdp_ready {
                    None
                } else {
                    Some(p.accent)
                };
                if compact_studio_btn(ui, p, "Launch ACP Chrome", launch_tone)
                    .on_hover_text(
                        "Launch a dedicated non-default Chrome profile (~/.local/share/ai-personas/chrome-acp-profile) with CDP (:9222) — required by Chrome 136+ because the default ~/.config/google-chrome profile blocks --remote-debugging-port. Your already-signed-in Chrome works directly over :18090 once extensions/gemini-acp-bridge is loaded via chrome://extensions.",
                    )
                    .clicked()
                {
                    state.launch_acp_chrome_async();
                    ui.ctx().request_repaint();
                }

                if in_cooldown {
                    let reset_resp = compact_studio_btn(ui, p, "Reset Cooldown", Some(p.amber))
                        .on_hover_text(
                            "Clear the Chrome ACP & fabric.sqlite circuit-breaker cooldown after resolving any check manually in Chrome, and immediately refresh workcell state.",
                        );
                    if reset_resp.clicked() {
                        state.clear_browser_circuit_breaker_and_refresh();
                        ui.ctx().request_repaint();
                    }
                }

                let ext_btn_tone = outdated_ext_hint.as_ref().map(|_| p.amber);
                let ext_btn_tip = outdated_ext_hint
                    .as_ref()
                    .map(|h| h.tooltip.as_str())
                    .unwrap_or(
                        "Open chrome://extensions in Chrome/Chromium to enable Developer Mode or inspect the Gemini ACP Bridge extension.",
                    );
                if compact_studio_btn(ui, p, "chrome://extensions", ext_btn_tone)
                    .on_hover_text(ext_btn_tip)
                    .clicked()
                {
                    state.open_chrome_extensions_async();
                    ui.ctx().request_repaint();
                }

                if compact_studio_btn(ui, p, "Copy Ext Path", None)
                    .on_hover_text(format!("Copy unpacked extension directory:\n{ext_path_str}"))
                    .clicked()
                {
                    ui.ctx().copy_text(ext_path_str.clone());
                }
            });

            if let Some(ref hint) = outdated_ext_hint {
                ui.add_space(4.0_f32);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                    ui.spacing_mut().item_spacing.y = 4.0_f32;
                    design::pill_tag(ui, &hint.pill, p.amber, true, false)
                        .on_hover_text(&hint.tooltip);
                    ui.label(
                        RichText::new(hint.inline)
                            .size(theme::CAPTION_TEXT)
                            .color(p.ink(p.amber)),
                    )
                    .on_hover_text(&hint.tooltip);
                });
            }

            ui.add_space(4.0_f32);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                ui.spacing_mut().item_spacing.y = 4.0_f32;
                ui.label(design::caption("SAFE PACE", p.muted));

                let auto_tip = {
                    let (auto_rph, auto_rpd, auto_spacing_ms) =
                        if state.browser_budget_preset == BrowserBudgetPreset::Auto {
                            gemini_safety
                                .as_ref()
                                .and_then(|s| {
                                    Some((
                                        s.envelope.max_requests_per_hour?,
                                        s.envelope.max_requests_per_day?,
                                        s.envelope.min_launch_spacing_ms,
                                    ))
                                })
                                .unwrap_or_else(|| {
                                    BrowserBudgetPreset::Auto.limits(state.detected_browser_plan)
                                })
                        } else {
                            BrowserBudgetPreset::Auto.limits(state.detected_browser_plan)
                        };
                    let auto_spacing_secs = auto_spacing_ms.div_ceil(1000);
                    let detected_plan_desc = state
                        .detected_browser_plan
                        .map(BrowserPlanTier::label)
                        .or_else(|| {
                            ext_model.and_then(parse_bridge_model_plan_tier).map(|tier| {
                                match tier {
                                    "Ultra" => "Google AI Ultra (bridge)",
                                    "Pro" => "Google AI Pro (bridge)",
                                    other => other,
                                }
                            })
                        })
                        .unwrap_or("not detected yet");
                    format!(
                        "Auto-match safe browser pace to your detected Gemini plan.\nDetected plan: {detected_plan_desc} · Resolved caps: >={auto_spacing_secs}s spacing · {auto_rph}/hr & {auto_rpd}/day"
                    )
                };
                let pace_opts = [
                    CompactPillOption {
                        value: BrowserBudgetPreset::Auto,
                        label: "Auto (Plan)",
                        tone: p.teal,
                        hover_tip: &auto_tip,
                    },
                    CompactPillOption {
                        value: BrowserBudgetPreset::Conservative,
                        label: "Conservative 6/hr",
                        tone: p.teal,
                        hover_tip: "Conservative pace: max 6/hr & 20/day with >=60s launch spacing (safest for Standard/Free accounts).",
                    },
                    CompactPillOption {
                        value: BrowserBudgetPreset::BalancedPro,
                        label: "Pro 10/hr",
                        tone: p.accent,
                        hover_tip: "Balanced Pro pace: max 10/hr & 40/day with >=45s launch spacing for Google AI Pro accounts.",
                    },
                    CompactPillOption {
                        value: BrowserBudgetPreset::PowerUltra,
                        label: "Ultra 12/hr",
                        tone: p.accent,
                        hover_tip: "Power Ultra pace: max 12/hr & 60/day with >=45s launch spacing for Google AI Ultra accounts.",
                    },
                ];
                let mut preset = state.browser_budget_preset;
                if render_compact_pill_group(
                    ui,
                    p,
                    "chrome-acp-safe-pace",
                    &mut preset,
                    &pace_opts,
                ) {
                    state.set_browser_budget_preset_async(preset);
                    ui.ctx().request_repaint();
                }

                design::pill_tag(ui, "1 tab · >=45s · 6h breaker", p.muted, true, false)
                    .on_hover_text(
                        "Immutable anti-abuse floors locked across every preset:\n• Max 1 concurrent Gemini browser tab\n• >=45s minimum launch spacing between dispatches\n• Automatic 6h+ circuit breaker on any unusual-traffic or rate-limit check",
                    );
            });

            ui.add_space(4.0_f32);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                ui.spacing_mut().item_spacing.y = 4.0_f32;

                if compact_studio_btn(ui, p, "Gemini Task", Some(p.accent)).clicked() {
                    state.launch_warm_browser_async(SurfaceTarget::GeminiTasks);
                    ui.ctx().request_repaint();
                }
                if compact_studio_btn(ui, p, "Gemini Chat", None).clicked() {
                    state.launch_warm_browser_async(SurfaceTarget::GeminiChat);
                    ui.ctx().request_repaint();
                }
                if compact_studio_btn(ui, p, "Gemini Agent", None).clicked() {
                    state.launch_warm_browser_async(SurfaceTarget::GeminiAgent);
                    ui.ctx().request_repaint();
                }
                if compact_studio_btn(ui, p, "Gemini Notebook", None).clicked() {
                    state.launch_warm_browser_async(SurfaceTarget::GeminiNotebook);
                    ui.ctx().request_repaint();
                }
            });

            if let Some(outcome) = state.last_browser_outcome.clone() {
                ui.add_space(4.0_f32);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                    match &outcome {
                        BrowserLaunchOutcome::SystemBrowserLaunched { url, launcher }
                        | BrowserLaunchOutcome::ContainerBrowserLaunched { url, launcher } => {
                            let note = format!(
                                "Browser launched ({launcher}) → {}",
                                clip_inline_url(url, 64)
                            );
                            ui.label(
                                RichText::new(note)
                                    .size(theme::CAPTION_TEXT)
                                    .color(p.ink(p.teal)),
                            )
                            .on_hover_text(url);
                        }
                        BrowserLaunchOutcome::HeadlessManualUrl { url, reason } => {
                            let note = format!(
                                "Open manually ({reason}) → {}",
                                clip_inline_url(url, 56)
                            );
                            ui.label(
                                RichText::new(note)
                                    .size(theme::CAPTION_TEXT)
                                    .color(p.ink(p.amber)),
                            )
                            .on_hover_text(format!("{reason}\n{url}"));
                            if compact_studio_btn(ui, p, "Copy URL", None).clicked() {
                                ui.ctx().copy_text(url.clone());
                            }
                        }
                    }
                });
            }
        });
}

pub fn render_fabric_summary_panel(ui: &mut eframe::egui::Ui, state: &mut StudioFabricState) {
    let p = theme::palette(ui);
    state.bind_repaint_ctx(ui.ctx());
    if state.poll() {
        ui.ctx().request_repaint();
    }
    if state.probing || state.probing_acp {
        ui.ctx()
            .request_repaint_after(design::calm_animation_interval(120));
    }

    design::editorial_card(ui, Some(p.accent), |ui| {
        // ── Header ──
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0_f32;
            ui.label(
                design::semibold("Subscription & Workcell Fabric", theme::SUBHEADING_TEXT)
                    .color(p.text),
            );
            let active_pools = state.active_pool_count();
            design::pill_tag(
                ui,
                &format!("{active_pools} pools active"),
                if active_pools > 0 { p.teal } else { p.muted },
                true,
                active_pools > 0,
            );
            design::action_at_right(ui, |ui| {
                let label = if state.probing { "Probing…" } else { "Refresh" };
                let resp = ui
                    .add_enabled_ui(!state.probing, |ui| {
                        compact_studio_btn(
                            ui,
                            &p,
                            label,
                            if state.probing { None } else { Some(p.accent) },
                        )
                    })
                    .inner;
                if resp.clicked() {
                    state.refresh_async();
                    ui.ctx().request_repaint();
                }
                if state.probing {
                    design::inline_calm_spinner(ui, 12.0_f32, p.accent);
                }
            });
        });

        if let Some(err) = &state.last_error {
            ui.add_space(6.0_f32);
            let fill = p.wash(p.coral);
            let ink = p.ink_on(p.coral, fill);
            egui::Frame::new()
                .fill(fill)
                .stroke(egui::Stroke::new(0.85_f32, p.border_for(p.coral)))
                .corner_radius(theme::RADIUS_SM)
                .inner_margin(egui::Margin::symmetric(9, 6))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Fabric error: {err}"))
                                .size(theme::SMALL_TEXT)
                                .color(ink),
                        )
                        .wrap(),
                    );
                });
        }

        ui.add_space(8.0_f32);
        design::divider_h(ui);
        ui.add_space(8.0_f32);

        // ── Workspace & Lane Controls ──
        egui::Frame::new()
            .fill(p.field)
            .stroke(egui::Stroke::new(0.85_f32, p.hairline))
            .corner_radius(theme::RADIUS_SM)
            .inner_margin(egui::Margin::symmetric(9, 5))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 7.0_f32;
                    ui.spacing_mut().item_spacing.y = 4.0_f32;
                    ui.label(design::caption("ROUTING STRATEGY", p.muted));

                    let mut strategy = state.routing_strategy;
                    let strategy_opts = [
                        CompactPillOption {
                            value: RoutingStrategy::MaxSubscriptionValue,
                            label: "Max Value",
                            tone: p.teal,
                            hover_tip: "Prioritize included subscription plans, expiring credits, and local/Colab compute before metered APIs.",
                        },
                        CompactPillOption {
                            value: RoutingStrategy::BalancedElastic,
                            label: "Balanced",
                            tone: p.accent,
                            hover_tip: "Balance cost, live quota headroom, queue depth, and latency across all eligible pools.",
                        },
                        CompactPillOption {
                            value: RoutingStrategy::StrictZeroRetention,
                            label: "Zero-Retention",
                            tone: p.blue,
                            hover_tip: "Exclude consumer subscription plans; route strictly to paid zero-retention APIs or private self-hosted compute.",
                        },
                    ];
                    if render_compact_pill_group(
                        ui,
                        &p,
                        "fabric-routing-strategy",
                        &mut strategy,
                        &strategy_opts,
                    ) {
                        state.set_routing_strategy_async(strategy);
                        ui.ctx().request_repaint();
                    }

                    if state.routing_strategy == RoutingStrategy::StrictZeroRetention
                        || state.confidential_workspace
                    {
                        design::pill_tag(ui, "CONSUMER PLANS EXCLUDED", p.muted, true, false)
                            .on_hover_text(
                                "Confidential / zero-retention mode active: consumer subscriptions are excluded from routing.",
                            );
                    }
                });
            });

        ui.add_space(6.0_f32);

        let mut confidential = state.confidential_workspace;
        if ui
            .checkbox(
                &mut confidential,
                RichText::new("Confidential workspace (exclude consumer subscription plans)")
                    .size(theme::SMALL_TEXT)
                    .color(p.text),
            )
            .changed()
        {
            state.set_confidential_workspace(confidential);
            if confidential {
                if state.routing_strategy != RoutingStrategy::StrictZeroRetention {
                    state.set_routing_strategy_async(RoutingStrategy::StrictZeroRetention);
                    ui.ctx().request_repaint();
                }
            } else if state.routing_strategy == RoutingStrategy::StrictZeroRetention {
                state.set_routing_strategy_async(RoutingStrategy::MaxSubscriptionValue);
                ui.ctx().request_repaint();
            }
        }

        let mut gemini_on = state.google_lanes.gemini_tasks_connected_app;
        let mut acp_on = state.google_lanes.antigravity_acp
            || state.pools.iter().any(|pool| {
                pool.enabled
                    && BUILTIN_ACP_PREF_SLUGS
                        .iter()
                        .any(|slug| pool_matches_acp_pref(&pool.surface, slug))
            });

        ui.add_space(4.0_f32);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 12.0_f32;
            if ui
                .checkbox(
                    &mut gemini_on,
                    RichText::new("Gemini Browser ACP (Task, Chat, Agent, Notebook · default on)")
                        .size(theme::BODY_TEXT)
                        .color(p.text),
                )
                .changed()
            {
                state.apply_gemini_browser_enabled(gemini_on);
            }
            if ui
                .checkbox(
                    &mut acp_on,
                    RichText::new("ACP Specialist Harness (default on)")
                        .size(theme::BODY_TEXT)
                        .color(p.text),
                )
                .changed()
            {
                state.local_pref_generation = state.local_pref_generation.wrapping_add(1);
                state.google_lanes.antigravity_acp = acp_on;
                for &slug in BUILTIN_ACP_PREF_SLUGS {
                    state.acp_enabled_overrides.insert(slug.to_owned(), acp_on);
                }
                for pool in &mut state.pools {
                    if BUILTIN_ACP_PREF_SLUGS
                        .iter()
                        .any(|slug| pool_matches_acp_pref(&pool.surface, slug))
                    {
                        pool.enabled = acp_on;
                    }
                }
                enqueue_fabric_pref_write(move || {
                    if let Ok(reg) = FabricRegistry::open_default() {
                        // CRITICAL: Use BUILTIN_ACP_PREF_SLUGS ("codex_acp", never "codex" or
                        // "chatgpt_codex_responses") so ChatGPT/Codex DirectWire is never touched.
                        for &surf in BUILTIN_ACP_PREF_SLUGS {
                            let _ = reg.set_surface_enabled(surf, acp_on);
                        }
                    }
                });
            }
        });

        ui.add_space(6.0_f32);

        // ── Loopback MCP Gateway & Chrome ACP Bridge Strip ──
        let mcp_url = state
            .entitlements
            .as_ref()
            .map(|e| e.mcp_gateway_url.clone())
            .unwrap_or_else(|| format!("http://127.0.0.1:{}/mcp", state.mcp_gateway_port));
        egui::Frame::new()
            .fill(p.field)
            .stroke(egui::Stroke::new(0.85_f32, p.hairline))
            .corner_radius(theme::RADIUS_SM)
            .inner_margin(egui::Margin::symmetric(9, 5))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 7.0_f32;
                    ui.spacing_mut().item_spacing.y = 4.0_f32;
                    let (badge, tone) = if state.mcp_gateway_live {
                        ("MCP LIVE", p.teal)
                    } else {
                        ("MCP STARTING", p.amber)
                    };
                    design::pill_tag(ui, badge, tone, true, true);
                    ui.label(
                        RichText::new(&mcp_url)
                            .monospace()
                            .size(theme::CAPTION_TEXT)
                            .color(p.muted),
                    );
                    if compact_studio_btn(ui, &p, "Copy MCP URL", None).clicked() {
                        ui.ctx().copy_text(mcp_url.clone());
                    }
                });
            });
        ui.add_space(5.0_f32);
        render_chrome_acp_bridge_strip(ui, &p, state);

        // ── Embedded ACP Specialist Agents Section ──
        ui.add_space(10.0_f32);
        design::divider_h(ui);
        ui.add_space(8.0_f32);
        render_acp_agents_section(ui, &p, state, false);

        // ── Signed-in Subscriptions & Models ──
        if !state.pools.is_empty() {
            ui.add_space(10.0_f32);
            design::divider_h(ui);
            ui.add_space(8.0_f32);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 7.0_f32;
                ui.label(design::caption("SIGNED-IN SUBSCRIPTIONS & MODELS", p.muted));
                design::pill_tag(
                    ui,
                    &state.pools.len().to_string(),
                    p.accent,
                    true,
                    false,
                );
            });
            ui.add_space(5.0_f32);
            let now_unix_u64 = ai_personas::fabric::now_unix_secs();
            let mut pending_breaker_resets: Vec<String> = Vec::new();
            for (idx, pool) in state.pools.iter().enumerate() {
                if idx > 0 {
                    ui.add_space(4.0_f32);
                }
                let quota = quota_info_for_pool(state, &pool.pool_id, &pool.surface);
                let safety_slug = PoolSurfaceKind::canonical_preference_slug(&pool.surface);
                let safety = state.surface_safety.get(&safety_slug);
                let has_active_breaker_or_cooldown = safety
                    .is_some_and(|s| safety_has_active_breaker_or_cooldown(s, now_unix_u64));
                egui::Frame::new()
                    .fill(p.panel)
                    .stroke(egui::Stroke::new(0.85_f32, p.hairline))
                    .corner_radius(theme::RADIUS_SM)
                    .inner_margin(egui::Margin::symmetric(9, 5))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0_f32;
                            ui.spacing_mut().item_spacing.y = 3.0_f32;
                            design::pill_tag(
                                ui,
                                if pool.enabled { "Active" } else { "Disabled" },
                                if pool.enabled { p.teal } else { p.muted },
                                true,
                                pool.enabled,
                            );
                            let (role_lbl, role_tone) = match pool.role {
                                ConstitutionalRole::DirectWire => ("DirectWire", p.accent),
                                ConstitutionalRole::DelegatedWorkcell => ("Workcell", p.blue),
                            };
                            design::pill_tag(ui, role_lbl, role_tone, true, false);
                            ui.label(
                                design::medium(&pool.label, theme::SMALL_TEXT).color(
                                    if pool.enabled { p.text } else { p.muted },
                                ),
                            );
                            if !pool.account_hint.trim().is_empty() {
                                ui.label(
                                    RichText::new(format!("({})", pool.account_hint))
                                        .size(theme::CAPTION_TEXT)
                                        .color(p.muted),
                                );
                            }
                            if let Some(m) = non_empty_str(pool.default_model.as_deref()) {
                                let badge = design::short_model_badge(&m);
                                design::pill_tag(ui, &badge, p.teal, true, false)
                                    .on_hover_text(format!("Default model: {m}"));
                            }
                            if let Some(q) = &quota {
                                design::pill_tag(ui, &q.label, q.tone.color(&p), true, false)
                                    .on_hover_text(&q.tooltip);
                            }
                            if let Some(s) = safety {
                                render_surface_safety_pills(
                                    ui,
                                    &p,
                                    Some(pool),
                                    s,
                                    state.detected_browser_plan,
                                    state.bridge.extension.detected_model.as_deref(),
                                    false,
                                );
                            }
                            if has_active_breaker_or_cooldown
                                && compact_studio_btn(ui, &p, "Reset", Some(p.amber))
                                    .on_hover_text(format!(
                                        "Clear active circuit breaker / cooldown for {} in fabric.sqlite.",
                                        pool.label
                                    ))
                                    .clicked()
                            {
                                pending_breaker_resets.push(safety_slug.clone());
                            }
                        });
                    });
            }
            for slug in pending_breaker_resets {
                state.clear_surface_circuit_breaker_and_refresh(&slug);
                ui.ctx().request_repaint();
            }
        }

        // ── Delegated Workcell Tasks ──
        if !state.delegated_tasks.is_empty() {
            ui.add_space(10.0_f32);
            design::divider_h(ui);
            ui.add_space(8.0_f32);
            let active_tasks = state.active_delegated_task_count();
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 7.0_f32;
                ui.label(design::caption("DELEGATED WORKCELL TASKS", p.muted));
                design::pill_tag(
                    ui,
                    &format!("{active_tasks} active / {}", state.delegated_tasks.len()),
                    if active_tasks > 0 { p.teal } else { p.muted },
                    true,
                    active_tasks > 0,
                );
            });
            ui.add_space(5.0_f32);
            let mut pending_launch: Option<SurfaceTarget> = None;
            for (idx, task) in state.delegated_tasks.iter().take(8).enumerate() {
                if idx > 0 {
                    ui.add_space(4.0_f32);
                }
                let did_failover = task.did_failover();
                let exec_surface = task.effective_execution_surface();
                let is_gemini_web = !did_failover && is_gemini_web_surface(&task.surface);
                let is_browser_handoff = !did_failover
                    && (is_gemini_web || task.surface.eq_ignore_ascii_case("browser_envelope"));
                let mode = SurfaceTarget::from_surface_str(&task.surface)
                    .map(|t| t.default_mode())
                    .unwrap_or("task");
                let (status_tone, status_dot) = match task.status.as_str() {
                    "running" => (p.teal, true),
                    "queued" | "waiting_consultation" => (p.amber, true),
                    "completed" => (p.green, false),
                    "failed" | "cancelled" | "uncertain" => (p.coral, false),
                    _ => (p.muted, false),
                };
                let surface_label = workcell_surface_label(exec_surface, false);
                let resolved_model = task_model_badge(task, &state.acp_probes);

                egui::Frame::new()
                    .fill(p.panel)
                    .stroke(egui::Stroke::new(0.85_f32, p.hairline))
                    .corner_radius(theme::RADIUS_SM)
                    .inner_margin(egui::Margin::symmetric(9, 6))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0_f32;
                            ui.spacing_mut().item_spacing.y = 3.0_f32;

                            ui.label(
                                RichText::new(&task.task_id)
                                    .monospace()
                                    .size(theme::CAPTION_TEXT)
                                    .color(p.muted),
                            );
                            design::pill_tag(ui, &task.status, status_tone, true, status_dot);
                            if did_failover {
                                let failover_pill = format!("CLI Failover → {surface_label}");
                                let hover = match non_empty_str(task.failover_reason.as_deref()) {
                                    Some(reason) => {
                                        format!("Requested {} — {reason}", task.surface)
                                    }
                                    None => format!(
                                        "Requested {} — executed via {exec_surface}",
                                        task.surface
                                    ),
                                };
                                design::pill_tag(ui, &failover_pill, p.amber, true, false)
                                    .on_hover_text(hover);
                            } else {
                                let transport_note = match task
                                    .execution_transport
                                    .as_deref()
                                    .map(str::trim)
                                    .map(str::to_ascii_lowercase)
                                    .as_deref()
                                {
                                    Some("chrome_extension") => " · Chrome Ext",
                                    Some("chrome_cdp") => " · Chrome CDP",
                                    _ => "",
                                };
                                design::pill_tag(ui, &surface_label, p.accent, false, false)
                                    .on_hover_text(format!(
                                        "Surface: {}{transport_note}",
                                        task.surface
                                    ));
                            }
                            if let Some((model_badge, model_hover)) = &resolved_model {
                                design::pill_tag(ui, model_badge, p.teal, true, false)
                                    .on_hover_text(model_hover);
                            }
                            if !task.actor.trim().is_empty() {
                                ui.label(
                                    design::medium(format!("· {}", task.actor), theme::SMALL_TEXT)
                                        .color(p.text),
                                );
                            }
                            if is_browser_handoff {
                                if compact_studio_btn(
                                    ui,
                                    &p,
                                    "Copy @AI-Personas Prompt",
                                    None,
                                )
                                .clicked()
                                {
                                    ui.ctx().copy_text(format_atomic_prompt_with_mode(
                                        &task.task_id,
                                        mode,
                                        task.effective_model.as_deref(),
                                    ));
                                }
                            } else if compact_studio_btn(ui, &p, "Copy ID", None).clicked() {
                                ui.ctx().copy_text(task.task_id.clone());
                            }
                            // Only show "Open Gemini" for active/non-failed-over Gemini browser surfaces.
                            if is_gemini_web
                                && compact_studio_btn(ui, &p, "Open Gemini", Some(p.accent))
                                    .clicked()
                            {
                                pending_launch = SurfaceTarget::from_surface_str(&task.surface)
                                    .or(Some(SurfaceTarget::GeminiTasks));
                            }
                        });
                        if let Some(brief) = non_empty_str(task.brief.as_deref()) {
                            ui.add_space(2.0_f32);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(brief)
                                        .size(theme::CAPTION_TEXT)
                                        .color(p.muted),
                                )
                                .truncate(),
                            );
                        }
                    });
            }
            if let Some(target) = pending_launch {
                state.launch_warm_browser_async(target);
                ui.ctx().request_repaint();
            }
        }

        // ── Live Persona Consultations ──
        if !state.delegated_consultations.is_empty() {
            ui.add_space(10.0_f32);
            design::divider_h(ui);
            ui.add_space(8.0_f32);
            let pending = state.pending_consultation_count();
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 7.0_f32;
                ui.label(design::caption("LIVE PERSONA CONSULTATIONS", p.muted));
                design::pill_tag(
                    ui,
                    &format!("{pending} pending / {}", state.delegated_consultations.len()),
                    if pending > 0 { p.amber } else { p.muted },
                    true,
                    pending > 0,
                );
            });
            ui.add_space(5.0_f32);
            for (idx, cons) in state.delegated_consultations.iter().take(6).enumerate() {
                if idx > 0 {
                    ui.add_space(4.0_f32);
                }
                let cons_tone = match cons.status.as_str() {
                    "pending" => p.amber,
                    "answered" | "completed" => p.teal,
                    "expired" => p.coral,
                    _ => p.muted,
                };
                egui::Frame::new()
                    .fill(p.panel)
                    .stroke(egui::Stroke::new(0.85_f32, p.hairline))
                    .corner_radius(theme::RADIUS_SM)
                    .inner_margin(egui::Margin::symmetric(9, 5))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0_f32;
                            ui.label(
                                RichText::new(&cons.consultation_id)
                                    .monospace()
                                    .size(theme::CAPTION_TEXT)
                                    .color(p.muted),
                            );
                            design::pill_tag(
                                ui,
                                &cons.status,
                                cons_tone,
                                true,
                                cons.status == "pending",
                            );
                            ui.label(
                                design::medium(
                                    format!("→ {}", cons.target_actor),
                                    theme::SMALL_TEXT,
                                )
                                .color(p.text),
                            );
                            ui.label(
                                RichText::new(cons.question.as_deref().unwrap_or("(question)"))
                                    .size(theme::SMALL_TEXT)
                                    .color(p.muted),
                            );
                        });
                    });
            }
        }

        // ── Pending Forge Proposals ──
        if !state.pending_proposals.is_empty() {
            ui.add_space(10.0_f32);
            design::divider_h(ui);
            ui.add_space(8.0_f32);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 7.0_f32;
                ui.label(design::caption("PENDING FORGE PROPOSALS", p.muted));
                design::pill_tag(
                    ui,
                    &state.pending_forge_proposals.to_string(),
                    p.amber,
                    true,
                    false,
                );
            });
            ui.add_space(5.0_f32);
            for (idx, prop) in state.pending_proposals.iter().enumerate() {
                if idx > 0 {
                    ui.add_space(4.0_f32);
                }
                egui::Frame::new()
                    .fill(p.panel)
                    .stroke(egui::Stroke::new(0.85_f32, p.hairline))
                    .corner_radius(theme::RADIUS_SM)
                    .inner_margin(egui::Margin::symmetric(9, 5))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0_f32;
                            design::pill_tag(ui, &prop.rfc_id, p.amber, true, false);
                            ui.label(
                                RichText::new(&prop.proposed_action)
                                    .size(theme::SMALL_TEXT)
                                    .color(p.text),
                            );
                            ui.label(
                                RichText::new(format!("({})", prop.source_organ))
                                    .size(theme::CAPTION_TEXT)
                                    .color(p.muted),
                            );
                        });
                    });
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bridge_status(connected: bool, version: Option<&str>) -> BrowserBridgeStatus {
        BrowserBridgeStatus {
            connected,
            extension_version: version.map(ToOwned::to_owned),
            ..Default::default()
        }
    }

    #[test]
    fn chrome_acp_outdated_extension_hint_respects_connection_and_semver() {
        assert!(chrome_acp_outdated_extension_hint(&bridge_status(false, Some("0.2.2"))).is_none());
        assert!(chrome_acp_outdated_extension_hint(&bridge_status(false, None)).is_none());
        assert!(chrome_acp_outdated_extension_hint(&bridge_status(true, None)).is_none());
        assert!(chrome_acp_outdated_extension_hint(&bridge_status(true, Some("0.2.5"))).is_none());
        assert!(chrome_acp_outdated_extension_hint(&bridge_status(true, Some("0.10.0"))).is_none());

        let hint = chrome_acp_outdated_extension_hint(&bridge_status(true, Some("0.2.2")))
            .expect("connected outdated 0.2.2 extension should produce hint");
        assert_eq!(
            hint.pill,
            format!("EXT v0.2.2 → v{EXPECTED_BROWSER_EXTENSION_VERSION}")
        );
        assert_eq!(
            hint.inline,
            "Reload unpacked extension in chrome://extensions to clear stale MV3 Service Worker cache."
        );
        assert!(hint.tooltip.contains("0.2.2"));
        assert!(hint.tooltip.contains(EXPECTED_BROWSER_EXTENSION_VERSION));
    }

    fn quota_window(headroom: f64, health: PoolHealthState, updated_unix: u64) -> QuotaWindow {
        QuotaWindow {
            pool_id: QuotaPoolId::new("google", "gemini_web_tasks", "test"),
            window_name: "default".to_owned(),
            headroom,
            remaining_units: None,
            total_units: None,
            reset_at_unix: None,
            server_clock_skew_secs: 0,
            health,
            queue_depth: 0,
            ewma_latency_ms: 1500.0,
            marginal_usd: 0.0,
            updated_unix,
        }
    }

    #[test]
    fn summarize_quota_windows_treats_expired_limits_as_healthy() {
        let now = 1_800_000_000_u64;

        // 5-hour-old expired pacing cooldown summarizes cleanly as healthy.
        let expired_cooldown = quota_window(
            0.85,
            PoolHealthState::Cooldown {
                reset_at_unix: now - 18_000,
                reason: "browser inter-task pacing cooldown".to_owned(),
            },
            now - 18_000,
        );
        let info = summarize_quota_windows_at(&[&expired_cooldown], None, false, now)
            .expect("expired cooldown should summarize as healthy");
        assert_eq!(info.tone, QuotaTone::Good);
        assert_eq!(info.label, "85% quota");

        // Exact boundary (reset_at_unix == now) is also routable/healthy.
        let boundary_cooldown = quota_window(
            1.0,
            PoolHealthState::Cooldown {
                reset_at_unix: now,
                reason: "browser inter-task pacing cooldown".to_owned(),
            },
            now,
        );
        let info = summarize_quota_windows_at(&[&boundary_cooldown], None, true, now)
            .expect("boundary expired cooldown should summarize as healthy");
        assert_eq!(info.tone, QuotaTone::Good);
        assert_eq!(info.label, "100%");

        // Expired Exhausted and RateLimited windows summarize as healthy.
        let expired_exhausted = quota_window(
            0.75,
            PoolHealthState::Exhausted {
                reset_at_unix: now - 60,
            },
            now - 60,
        );
        let info = summarize_quota_windows_at(&[&expired_exhausted], None, false, now)
            .expect("expired exhausted window should summarize as healthy");
        assert_eq!(info.tone, QuotaTone::Good);
        assert_eq!(info.label, "75% quota");

        let expired_rate_limited = quota_window(
            0.90,
            PoolHealthState::RateLimited {
                retry_after_unix: now - 30,
            },
            now - 30,
        );
        let info = summarize_quota_windows_at(&[&expired_rate_limited], None, false, now)
            .expect("expired rate-limited window should summarize as healthy");
        assert_eq!(info.tone, QuotaTone::Good);
        assert_eq!(info.label, "90% quota");

        // Active future Cooldown / Exhausted / RateLimited windows still show their warning/critical labels.
        let active_cooldown = quota_window(
            0.85,
            PoolHealthState::Cooldown {
                reset_at_unix: now + 125,
                reason: "browser inter-task pacing cooldown".to_owned(),
            },
            now,
        );
        let info = summarize_quota_windows_at(&[&active_cooldown], None, false, now)
            .expect("active cooldown should produce cooldown badge");
        assert_eq!(info.tone, QuotaTone::Warn);
        assert_eq!(info.label, "Cooldown 2m 5s");
        assert!(info.tooltip.contains("browser inter-task pacing cooldown"));

        let active_exhausted = quota_window(
            f64::NAN,
            PoolHealthState::Exhausted {
                reset_at_unix: now + 300,
            },
            now,
        );
        let info = summarize_quota_windows_at(&[&active_exhausted], None, false, now)
            .expect("active exhausted window should produce exhausted badge");
        assert_eq!(info.tone, QuotaTone::Critical);
        assert_eq!(info.label, "Exhausted");

        let active_exhausted_pct = quota_window(
            0.0,
            PoolHealthState::Exhausted {
                reset_at_unix: now + 300,
            },
            now,
        );
        let info = summarize_quota_windows_at(&[&active_exhausted_pct], None, false, now)
            .expect("active exhausted window with headroom should produce exhausted badge");
        assert_eq!(info.tone, QuotaTone::Critical);
        assert_eq!(info.label, "0% · exhausted");

        let active_rate_limited = quota_window(
            f64::NAN,
            PoolHealthState::RateLimited {
                retry_after_unix: now + 90,
            },
            now,
        );
        let info = summarize_quota_windows_at(&[&active_rate_limited], None, false, now)
            .expect("active rate-limited window should produce rate-limited badge");
        assert_eq!(info.tone, QuotaTone::Warn);
        assert_eq!(info.label, "Rate limited");

        let active_rate_limited_pct = quota_window(
            0.50,
            PoolHealthState::RateLimited {
                retry_after_unix: now + 90,
            },
            now,
        );
        let info = summarize_quota_windows_at(&[&active_rate_limited_pct], None, false, now)
            .expect("active rate-limited window with headroom should produce limited badge");
        assert_eq!(info.tone, QuotaTone::Warn);
        assert_eq!(info.label, "50% · limited");

        // Smoke-check live-clock entrypoint `summarize_quota_windows`.
        let live_now = ai_personas::fabric::now_unix_secs();
        let live_expired = quota_window(
            0.80,
            PoolHealthState::Cooldown {
                reset_at_unix: live_now.saturating_sub(18_000),
                reason: "browser inter-task pacing cooldown".to_owned(),
            },
            live_now.saturating_sub(18_000),
        );
        let info = summarize_quota_windows(&[&live_expired], None, false)
            .expect("live expired cooldown should summarize as healthy");
        assert_eq!(info.tone, QuotaTone::Good);
        assert_eq!(info.label, "80% quota");

        let live_active = quota_window(
            0.80,
            PoolHealthState::Cooldown {
                reset_at_unix: live_now.saturating_add(600),
                reason: "browser inter-task pacing cooldown".to_owned(),
            },
            live_now,
        );
        let info = summarize_quota_windows(&[&live_active], None, false)
            .expect("live active cooldown should show cooldown");
        assert_eq!(info.tone, QuotaTone::Warn);
        assert!(info.label.starts_with("Cooldown "));
    }

    #[test]
    fn cooldown_repaint_interval_stays_idle_for_manual_reset_and_aligns_hours() {
        // Manual-reset latched (effective_cooldown_until == 0) or expired => 0.0 Hz idle.
        assert_eq!(cooldown_repaint_interval(0, 1_800_000_000), None);
        assert_eq!(cooldown_repaint_interval(1_800_000_000, 1_800_000_000), None);
        // Under 1 hour (seconds shown): 1 Hz.
        assert_eq!(
            cooldown_repaint_interval(1_800_000_500, 1_800_000_000),
            Some(Duration::from_secs(1))
        );
        // Over 1 hour (`Xh Ym` shown, no seconds): wake at next minute boundary.
        assert_eq!(
            cooldown_repaint_interval(1_800_007_245, 1_800_000_000),
            Some(Duration::from_secs(45))
        );
    }

    #[test]
    fn probe_error_does_not_clear_unrelated_active_probe_flags() {
        let mut state = StudioFabricState {
            probing: true,
            probing_acp: true,
            workcell_probing: true,
            ..StudioFabricState::default()
        };
        state.probing_flag.store(true, Ordering::Release);
        state.probing_acp_flag.store(true, Ordering::Release);
        state.workcell_probing_flag.store(true, Ordering::Release);
        let _ = state
            .tx
            .send(FabricProbeEvent::ProbeError("unrelated error".into()));
        assert!(state.poll());
        assert_eq!(state.last_error.as_deref(), Some("unrelated error"));
        assert!(state.probing);
        assert!(state.probing_acp);
        assert!(state.workcell_probing);

        // Once a worker's RAII guard drops (even on panic), poll reconciles ONLY that lane.
        state.workcell_probing_flag.store(false, Ordering::Release);
        assert!(state.poll());
        assert!(!state.workcell_probing);
        assert!(state.probing);
        assert!(state.probing_acp);
    }

    #[test]
    fn gemini_checkbox_override_survives_stale_refreshed_snapshot() {
        let mut state = StudioFabricState {
            local_pref_generation: 2,
            gemini_enabled_override: Some(false),
            ..StudioFabricState::default()
        };
        state.google_lanes.gemini_tasks_connected_app = false;

        let gemini_pool = EnrolledPool {
            pool_id: QuotaPoolId::new("google", "gemini_web_tasks", "test"),
            vendor: "google".to_owned(),
            surface: "gemini_web_tasks".to_owned(),
            role: ConstitutionalRole::DelegatedWorkcell,
            label: "Gemini Tasks".to_owned(),
            account_hint: String::new(),
            endpoint: None,
            default_model: None,
            plan_slug: None,
            monthly_list_usd: None,
            included_units: None,
            enabled: true,
            updated_unix: 0,
        };

        let _ = state.tx.send(FabricProbeEvent::Refreshed(Box::new(
            FabricRefreshedPayload {
                pools: vec![gemini_pool],
                quota_windows: Vec::new(),
                surface_safety: BTreeMap::new(),
                entitlements: EntitlementProbeSummary {
                    colab: ColabProbeStatus::default(),
                    google_oauth_email: None,
                    google_oauth_signed_in: true,
                    local_llm: LocalLlmProbeStatus::default(),
                    acp_agents: Vec::new(),
                    agy_remaining_fraction: None,
                    detected_credit_keys: Vec::new(),
                    tunnel: TunnelAvailability {
                        configured_public_url: None,
                        cloudflared_path: None,
                        tailscale_path: None,
                    },
                    mcp_gateway_url: String::new(),
                    workcell_companion_url: String::new(),
                    mcp_pairing_snippet: String::new(),
                    discovery_report: DiscoveredSubscriptionsReport::default(),
                    probed_unix: 0,
                },
                acp_probes: BTreeMap::new(),
                surface_enabled: BTreeMap::new(),
                surface_models: BTreeMap::new(),
                routing_strategy: RoutingStrategy::default(),
                browser_budget_preset: BrowserBudgetPreset::default(),
                detected_browser_plan: None,
                delegated_tasks: Vec::new(),
                delegated_consultations: Vec::new(),
                evolution_proposals: Vec::new(),
                mcp_gateway: None,
                pref_gen: 1, // stale compared to local_pref_generation == 2
            },
        )));
        assert!(state.poll());
        assert!(!state.google_lanes.gemini_tasks_connected_app);
        assert!(!state.pools[0].enabled);
    }
}
