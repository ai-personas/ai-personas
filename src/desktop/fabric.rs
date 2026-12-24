//! Unified Persona Studio Subscription & Workcell Fabric state machine (`src/desktop/fabric.rs`).

use crate::desktop::{design, theme};
use ai_personas::colab_cli::accelerators::ColabAuthMode;
use ai_personas::colab_cli::cli_bridge::probe_auth;
use ai_personas::colab_cli::runtime::load_live_colab_state;
use ai_personas::fabric::{
    discover_and_enroll_logged_in_subscriptions, ConstitutionalRole, DiscoveredSubscriptionsReport,
    EnrolledPool, FabricRegistry, PersonaRoutingPolicy, PoolHealthState, QuotaPoolId, QuotaWindow,
};
use ai_personas::local_llm::runtime::load_live_server_state;
use ai_personas::neural::homeostasis::EvolutionProposal;
use ai_personas::neural::mcp_gateway::{
    any_browser_bridge_status, browser_bridge_generation, browser_bridge_status,
    clear_browser_circuit_breaker, ensure_workspace_mcp_gateway, probe_chrome_cdp_version,
    BrowserBridgeStatus,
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
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

pub const DEFAULT_MCP_GATEWAY_PORT: u16 = 18090;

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

pub enum FabricProbeEvent {
    Refreshed {
        pools: Vec<EnrolledPool>,
        quota_windows: Vec<QuotaWindow>,
        entitlements: EntitlementProbeSummary,
        acp_probes: BTreeMap<String, AcpSessionModels>,
        surface_enabled: BTreeMap<String, bool>,
        surface_models: BTreeMap<String, String>,
        delegated_tasks: Vec<DelegatedTaskRow>,
        delegated_consultations: Vec<DelegatedConsultationRow>,
        mcp_gateway: Option<(u16, String)>,
        pref_gen: u64,
    },
    AcpModelsProbed {
        acp_probes: BTreeMap<String, AcpSessionModels>,
        pools: Option<Vec<EnrolledPool>>,
        quota_windows: Option<Vec<QuotaWindow>>,
        surface_enabled: Option<BTreeMap<String, bool>>,
        surface_models: Option<BTreeMap<String, String>>,
        pref_gen: u64,
    },
    WorkcellRefreshed {
        delegated_tasks: Vec<DelegatedTaskRow>,
        delegated_consultations: Vec<DelegatedConsultationRow>,
    },
    BridgeStatusUpdated(BrowserBridgeSnapshot),
    WarmBrowserOutcome(BrowserLaunchOutcome),
    ProbeError(String),
}

pub struct StudioFabricState {
    pub workspace_root: Option<PathBuf>,
    pub pools: Vec<EnrolledPool>,
    pub quota_windows: Vec<QuotaWindow>,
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
    pub pending_proposals: Vec<EvolutionProposal>,
    pub pending_forge_proposals: usize,
    pub last_ticket_seed: Option<AtomicTicketSeed>,
    pub last_browser_outcome: Option<BrowserLaunchOutcome>,
    pub last_error: Option<String>,
    pub probing: bool,
    pub probing_acp: bool,
    pub workcell_probing: bool,
    bridge_probing: bool,
    bridge_last_polled: Option<Instant>,
    bridge_last_generation: u64,
    workcell_refresh_queued: bool,
    local_pref_generation: u64,
    acp_enabled_overrides: BTreeMap<String, bool>,
    acp_model_overrides: BTreeMap<String, Option<String>>,
    fallback_acp_agents: Option<Vec<AcpAgentDescriptor>>,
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
            pending_proposals: Vec::new(),
            pending_forge_proposals: 0,
            last_ticket_seed: None,
            last_browser_outcome: None,
            last_error: None,
            probing: false,
            probing_acp: false,
            workcell_probing: false,
            bridge_probing: false,
            bridge_last_polled: None,
            bridge_last_generation: 0,
            workcell_refresh_queued: false,
            local_pref_generation: 0,
            acp_enabled_overrides: BTreeMap::new(),
            acp_model_overrides: BTreeMap::new(),
            fallback_acp_agents: None,
            tx,
            rx,
        }
    }
}

impl StudioFabricState {
    pub fn set_workspace_root(&mut self, root: PathBuf) {
        self.workspace_root = Some(root);
    }

    pub fn set_mcp_gateway(&mut self, port: u16, lease_token: impl Into<String>) {
        self.mcp_gateway_port = port;
        self.mcp_lease_token = lease_token.into();
    }

    pub fn set_mcp_gateway_live(&mut self, live: bool) {
        self.mcp_gateway_live = live;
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
        let tx = self.tx.clone();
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
        });
    }

    pub fn launch_acp_chrome_async(&mut self) {
        let tx = self.tx.clone();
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
        });
    }

    pub fn open_chrome_extensions_async(&mut self) {
        let tx = self.tx.clone();
        std::thread::spawn(move || match open_chrome_extensions_page() {
            Ok(outcome) => {
                let _ = tx.send(FabricProbeEvent::WarmBrowserOutcome(outcome));
            }
            Err(err) => {
                let _ = tx.send(FabricProbeEvent::ProbeError(err));
            }
        });
    }

    pub fn clear_browser_circuit_breaker_and_refresh(&mut self) {
        if let Some(ws_root) = self.workspace_root.as_deref() {
            clear_browser_circuit_breaker(ws_root);
        }
        self.bridge.extension.circuit_breaker_until_unix = 0;
        self.bridge.extension.circuit_breaker_reason = None;
        self.bridge_last_polled = None;
        self.refresh_workcell_async();
    }

    pub fn poll_bridge_reactive(&mut self, ctx: &egui::Context) {
        if self.poll() {
            ctx.request_repaint();
        }
        let current_gen = browser_bridge_generation();
        let gen_bumped = current_gen != self.bridge_last_generation;
        let timer_due = self
            .bridge_last_polled
            .is_none_or(|last| last.elapsed() >= Duration::from_secs(2));
        if (gen_bumped || timer_due) && !self.bridge_probing {
            self.bridge_probing = true;
            self.bridge_last_polled = Some(Instant::now());
            self.bridge_last_generation = current_gen;
            let tx = self.tx.clone();
            let workspace_root = self.workspace_root.clone();
            let ctx_wake = ctx.clone();
            std::thread::spawn(move || {
                let snapshot = probe_browser_bridge_sync(workspace_root.as_deref());
                let _ = tx.send(FabricProbeEvent::BridgeStatusUpdated(snapshot));
                ctx_wake.request_repaint();
            });
        }
        ctx.request_repaint_after(Duration::from_secs(2));
    }

    pub fn refresh_async(&mut self) {
        if self.probing {
            return;
        }
        self.probing = true;
        let tx = self.tx.clone();
        let port = self.mcp_gateway_port;
        let token = self.mcp_lease_token.clone();
        let workspace_root = self.workspace_root.clone();
        let pref_gen = self.local_pref_generation;
        std::thread::spawn(move || {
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
            let (delegated_tasks, delegated_consultations) = workspace_root
                .as_deref()
                .map(read_workspace_workcell_snapshot)
                .unwrap_or_default();
            match FabricRegistry::open_default().and_then(|r| {
                let report = discover_and_enroll_logged_in_subscriptions(&r);
                let pools = r.list_pools()?;
                let quota_windows = r.list_quota_windows().unwrap_or_default();
                let (surface_enabled, surface_models) = read_acp_surface_preferences(&r);
                Ok((pools, quota_windows, surface_enabled, surface_models, report))
            }) {
                Ok((pools, quota_windows, surface_enabled, surface_models, report)) => {
                    let entitlements =
                        probe_entitlements_sync(active_port, &active_token, report);
                    let mut acp_probes = BTreeMap::new();
                    for agent in &entitlements.acp_agents {
                        if agent.installed && agent.transport == AcpTransport::StdioAcp {
                            if let Some(Ok(models)) =
                                get_or_probe_acp_models(agent, false, Duration::from_secs(6))
                            {
                                acp_probes.insert(agent.id.clone(), models);
                            }
                        }
                    }
                    let _ = tx.send(FabricProbeEvent::Refreshed {
                        pools,
                        quota_windows,
                        entitlements,
                        acp_probes,
                        surface_enabled,
                        surface_models,
                        delegated_tasks,
                        delegated_consultations,
                        mcp_gateway,
                        pref_gen,
                    });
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
        if self.probing_acp {
            return;
        }
        self.probing_acp = true;
        let tx = self.tx.clone();
        let pref_gen = self.local_pref_generation;
        std::thread::spawn(move || {
            let agents = scan_installed_acp_agents();
            let stdio_agents: Vec<AcpAgentDescriptor> = agents
                .into_iter()
                .filter(|a| a.installed && a.transport == AcpTransport::StdioAcp)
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
            let (pools, quota_windows, surface_enabled, surface_models) =
                match FabricRegistry::open_default() {
                    Ok(r) => {
                        let _ = discover_and_enroll_logged_in_subscriptions(&r);
                        let pools = r.list_pools().ok();
                        let windows = r.list_quota_windows().ok();
                        let (en, mods) = read_acp_surface_preferences(&r);
                        (pools, windows, Some(en), Some(mods))
                    }
                    Err(_) => (None, None, None, None),
                };
            let _ = tx.send(FabricProbeEvent::AcpModelsProbed {
                acp_probes,
                pools,
                quota_windows,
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
        if self.workcell_probing {
            self.workcell_refresh_queued = true;
            return;
        }
        self.workcell_probing = true;
        self.workcell_refresh_queued = false;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let (delegated_tasks, delegated_consultations) =
                read_workspace_workcell_snapshot(&root);
            let _ = tx.send(FabricProbeEvent::WorkcellRefreshed {
                delegated_tasks,
                delegated_consultations,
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
    }

    fn overlay_local_acp_overrides_onto_pools(&mut self) {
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
        std::thread::spawn(move || {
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
        std::thread::spawn(move || {
            if let Ok(reg) = FabricRegistry::open_default() {
                let _ = reg.set_surface_default_model(&safe_slug, clean.as_deref());
            }
        });
    }

    fn acp_agents_snapshot(&mut self) -> Vec<AcpAgentDescriptor> {
        if let Some(ent) = &self.entitlements {
            if !ent.acp_agents.is_empty() {
                return ent.acp_agents.clone();
            }
        }
        if self.fallback_acp_agents.is_none() {
            self.fallback_acp_agents = Some(scan_installed_acp_agents());
        }
        self.fallback_acp_agents.clone().unwrap_or_default()
    }

    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        let mut rerun_workcell = false;
        while let Ok(ev) = self.rx.try_recv() {
            changed = true;
            match ev {
                FabricProbeEvent::Refreshed {
                    pools,
                    quota_windows,
                    entitlements,
                    acp_probes,
                    surface_enabled,
                    surface_models,
                    delegated_tasks,
                    delegated_consultations,
                    mcp_gateway,
                    pref_gen,
                } => {
                    self.probing = false;
                    if let Some((gw_port, gw_token)) = mcp_gateway {
                        self.mcp_gateway_port = gw_port;
                        self.mcp_lease_token = gw_token;
                        self.mcp_gateway_live = true;
                    }
                    for (agent_id, models) in acp_probes {
                        self.acp_probes.insert(agent_id, models);
                    }
                    self.pools = pools;
                    self.quota_windows = quota_windows;
                    self.entitlements = Some(entitlements);
                    self.delegated_tasks = delegated_tasks;
                    self.delegated_consultations = delegated_consultations;
                    self.last_error = None;
                    if pref_gen == self.local_pref_generation {
                        self.acp_enabled_overrides = surface_enabled;
                        self.acp_model_overrides = surface_models
                            .into_iter()
                            .map(|(k, v)| (k, Some(v)))
                            .collect();
                    } else {
                        self.overlay_local_acp_overrides_onto_pools();
                    }
                    self.recompute_google_lanes();
                }
                FabricProbeEvent::AcpModelsProbed {
                    acp_probes,
                    pools,
                    quota_windows,
                    surface_enabled,
                    surface_models,
                    pref_gen,
                } => {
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
                } => {
                    self.workcell_probing = false;
                    self.delegated_tasks = delegated_tasks;
                    self.delegated_consultations = delegated_consultations;
                    if self.workcell_refresh_queued {
                        rerun_workcell = true;
                    }
                }
                FabricProbeEvent::BridgeStatusUpdated(snapshot) => {
                    self.bridge_probing = false;
                    self.bridge = snapshot;
                }
                FabricProbeEvent::WarmBrowserOutcome(outcome) => {
                    self.last_browser_outcome = Some(outcome);
                    self.last_error = None;
                    self.bridge_last_polled = None;
                }
                FabricProbeEvent::ProbeError(err) => {
                    self.probing = false;
                    self.probing_acp = false;
                    self.bridge_probing = false;
                    self.last_error = Some(err);
                }
            }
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
        self.delegated_tasks
            .iter()
            .filter(|t| {
                matches!(
                    t.status.as_str(),
                    "queued" | "running" | "waiting_consultation"
                )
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

fn load_object_json(db: &Connection, digest: &str) -> Option<serde_json::Value> {
    let bytes: Vec<u8> = db
        .query_row(
            "SELECT bytes FROM objects WHERE digest=?1",
            params![digest],
            |r| r.get(0),
        )
        .optional()
        .ok()??;
    serde_json::from_slice(&bytes).ok()
}

fn resolve_task_model_from_sqlite(
    db: &Connection,
    has_model_cols: bool,
    task_id: &str,
) -> (Option<String>, Option<String>) {
    type RawModelRow = (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let sql = if has_model_cols {
        "SELECT effective_model, effective_model_name, result_digest, brief_digest FROM delegated_tasks WHERE task_id=?1"
    } else {
        "SELECT NULL, NULL, result_digest, brief_digest FROM delegated_tasks WHERE task_id=?1"
    };
    let row: Option<RawModelRow> = db
        .query_row(sql, params![task_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .optional()
        .ok()
        .flatten();
    let Some((col_model, col_name, result_digest, brief_digest)) = row else {
        return (None, None);
    };
    let mut model = non_empty_str(col_model.as_deref());
    let mut model_name = non_empty_str(col_name.as_deref());
    if model.is_none() || model_name.is_none() {
        if let Some(res_obj) = result_digest
            .as_deref()
            .and_then(|d| load_object_json(db, d))
        {
            if model.is_none() {
                model = non_empty_str(res_obj.get("effective_model").and_then(|v| v.as_str()));
            }
            if model_name.is_none() {
                model_name =
                    non_empty_str(res_obj.get("effective_model_name").and_then(|v| v.as_str()));
            }
        }
    }
    if model.is_none() {
        if let Some(brief_obj) = brief_digest
            .as_deref()
            .and_then(|d| load_object_json(db, d))
        {
            model = non_empty_str(brief_obj.get("model").and_then(|v| v.as_str()));
        }
    }
    (model, model_name)
}

fn resolve_task_execution_from_sqlite(
    db: &Connection,
    has_exec_cols: bool,
    task_id: &str,
) -> (Option<String>, Option<String>, Option<String>) {
    type RawExecRow = (
        Option<String>,
        Option<String>,
        Option<String>,
        Option<String>,
    );
    let sql = if has_exec_cols {
        "SELECT execution_surface, execution_transport, failover_reason, result_digest FROM delegated_tasks WHERE task_id=?1"
    } else {
        "SELECT NULL, NULL, NULL, result_digest FROM delegated_tasks WHERE task_id=?1"
    };
    let row: Option<RawExecRow> = db
        .query_row(sql, params![task_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .optional()
        .ok()
        .flatten();
    let Some((col_surface, col_transport, col_reason, result_digest)) = row else {
        return (None, None, None);
    };
    let mut exec_surface = non_empty_str(col_surface.as_deref());
    let mut exec_transport = non_empty_str(col_transport.as_deref());
    let mut failover_reason = non_empty_str(col_reason.as_deref());
    if exec_surface.is_none() || exec_transport.is_none() || failover_reason.is_none() {
        if let Some(res_obj) = result_digest
            .as_deref()
            .and_then(|d| load_object_json(db, d))
        {
            if exec_surface.is_none() {
                exec_surface =
                    non_empty_str(res_obj.get("execution_surface").and_then(|v| v.as_str()));
            }
            if exec_transport.is_none() {
                exec_transport =
                    non_empty_str(res_obj.get("execution_transport").and_then(|v| v.as_str()));
            }
            if failover_reason.is_none() {
                failover_reason =
                    non_empty_str(res_obj.get("failover_reason").and_then(|v| v.as_str()));
            }
        }
    }
    (exec_surface, exec_transport, failover_reason)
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
    let Ok(db) = crate::desktop::neural::data::open(workspace_root) else {
        return (Vec::new(), Vec::new());
    };
    let Ok(payload) = list_tasks_and_consultations(&db, None) else {
        return (Vec::new(), Vec::new());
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
            if effective_model.is_none() || effective_model_name.is_none() {
                let (sql_model, sql_name) =
                    resolve_task_model_from_sqlite(&db, has_model_cols, &task_id);
                if effective_model.is_none() {
                    effective_model = sql_model;
                }
                if effective_model_name.is_none() {
                    effective_model_name = sql_name;
                }
            }
            let mut execution_surface = non_empty_str(v["execution_surface"].as_str());
            let mut execution_transport = non_empty_str(v["execution_transport"].as_str());
            let mut failover_reason = non_empty_str(v["failover_reason"].as_str());
            if execution_surface.is_none()
                || execution_transport.is_none()
                || failover_reason.is_none()
            {
                let (sql_es, sql_et, sql_fr) =
                    resolve_task_execution_from_sqlite(&db, has_exec_cols, &task_id);
                if execution_surface.is_none() {
                    execution_surface = sql_es;
                }
                if execution_transport.is_none() {
                    execution_transport = sql_et;
                }
                if failover_reason.is_none() {
                    failover_reason = sql_fr;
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
    (tasks, consultations)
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

#[derive(Clone, Copy)]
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

fn summarize_quota_windows(
    windows: &[&QuotaWindow],
    extra_fraction: Option<f64>,
    compact: bool,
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
        match &w.health {
            PoolHealthState::Healthy => {}
            other => {
                let replace = match worst_health {
                    None => true,
                    Some(PoolHealthState::Exhausted { .. }) => false,
                    Some(PoolHealthState::Unauthenticated) => {
                        matches!(other, PoolHealthState::Exhausted { .. })
                    }
                    _ => true,
                };
                if replace {
                    worst_health = Some(other);
                }
            }
        }
    }

    if let Some(health) = worst_health {
        let pct_str = min_headroom
            .map(|h| format!("{:.0}%", (h.clamp(0.0, 1.0) * 100.0).round()))
            .unwrap_or_default();
        return Some(match health {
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
        .filter(|a| a.installed && !(a.id == "codex" && a.transport != AcpTransport::StdioAcp))
        .count();
    let has_probeable_stdio = agents
        .iter()
        .any(|a| a.installed && a.transport == AcpTransport::StdioAcp);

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
        let codex_cli_only =
            agent.id == "codex" && agent.installed && agent.transport != AcpTransport::StdioAcp;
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

const CHROME_ACP_SAFEGUARD_TIP: &str =
    "Single reusable tab · max 1 concurrent Gemini Browser session · inter-task cooldown active";

fn format_cooldown_remaining(remaining_secs: i64) -> String {
    let secs = remaining_secs.max(0);
    if secs >= 60 {
        format!("{}m {}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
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
    let in_cooldown = state.bridge.extension.circuit_breaker_until_unix > now_unix;
    if in_cooldown {
        ui.ctx().request_repaint_after(Duration::from_secs(1));
    }

    let ext_live = state.bridge.extension.connected;
    let cdp_live = state.bridge.cdp_url.is_some();
    let cdp_ready = cdp_live && state.bridge.cdp_script_ready;

    let ext_model = state
        .bridge
        .extension
        .detected_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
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

    let (br_badge, br_tone, br_dot, br_tip): (String, Color32, bool, String) = if in_cooldown {
        let remaining = format_cooldown_remaining(
            state
                .bridge
                .extension
                .circuit_breaker_until_unix
                .saturating_sub(now_unix),
        );
        let tip = match cooldown_reason {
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
                        "Chrome MV3 Extension and CDP bridge are both live ({}). Gemini Browser tasks stream and call MCP live.\n{CHROME_ACP_SAFEGUARD_TIP}",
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
                        "Chrome MV3 Extension bridge connected ({}). Agents inside Gemini Browser stream and call MCP live.\n{CHROME_ACP_SAFEGUARD_TIP}",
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
                        "Chrome DevTools Protocol bridge ready ({cdp_desc}). Gemini Browser tasks can drive Chrome directly over CDP.\n{CHROME_ACP_SAFEGUARD_TIP}"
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
                        "Launch an isolated ACP-ready Chrome profile with CDP (:9222) and auto-load the Gemini ACP Bridge extension.",
                    )
                    .clicked()
                {
                    state.launch_acp_chrome_async();
                    ui.ctx().request_repaint();
                }

                if in_cooldown {
                    let has_ws = state.workspace_root.is_some();
                    let reset_resp = ui
                        .add_enabled_ui(has_ws, |ui| {
                            compact_studio_btn(ui, p, "Reset Cooldown", Some(p.amber))
                        })
                        .inner
                        .on_hover_text(
                            "Clear the Chrome ACP circuit-breaker cooldown after resolving any check manually in Chrome, and immediately refresh workcell state.",
                        )
                        .on_disabled_hover_text(
                            "Open a workspace to reset its Chrome ACP circuit-breaker cooldown.",
                        );
                    if reset_resp.clicked() {
                        state.clear_browser_circuit_breaker_and_refresh();
                        ui.ctx().request_repaint();
                    }
                }

                if compact_studio_btn(ui, p, "chrome://extensions", None)
                    .on_hover_text(
                        "Open chrome://extensions in Chrome/Chromium to enable Developer Mode or inspect the Gemini ACP Bridge extension.",
                    )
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

            ui.add_space(4.0_f32);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                ui.spacing_mut().item_spacing.y = 4.0_f32;

                if compact_studio_btn(ui, p, "Gemini Task", Some(p.accent)).clicked() {
                    state.launch_warm_browser_async(SurfaceTarget::GeminiTasks);
                }
                if compact_studio_btn(ui, p, "Gemini Chat", None).clicked() {
                    state.launch_warm_browser_async(SurfaceTarget::GeminiChat);
                }
                if compact_studio_btn(ui, p, "Gemini Agent", None).clicked() {
                    state.launch_warm_browser_async(SurfaceTarget::GeminiAgent);
                }
                if compact_studio_btn(ui, p, "Gemini Notebook", None).clicked() {
                    state.launch_warm_browser_async(SurfaceTarget::GeminiNotebook);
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
                state.google_lanes.gemini_tasks_connected_app = gemini_on;
                for pool in &mut state.pools {
                    if is_gemini_web_surface(&pool.surface) {
                        pool.enabled = gemini_on;
                    }
                }
                std::thread::spawn(move || {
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
                std::thread::spawn(move || {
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
            for (idx, pool) in state.pools.iter().enumerate() {
                if idx > 0 {
                    ui.add_space(4.0_f32);
                }
                let quota = quota_info_for_pool(state, &pool.pool_id, &pool.surface);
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
                        });
                    });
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
