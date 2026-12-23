//! Unified Persona Studio Subscription & Workcell Fabric state machine (`src/desktop/fabric.rs`).

use ai_personas::colab_cli::accelerators::ColabAuthMode;
use ai_personas::colab_cli::cli_bridge::probe_auth;
use ai_personas::colab_cli::runtime::load_live_colab_state;
use ai_personas::fabric::{
    discover_and_enroll_logged_in_subscriptions, DiscoveredSubscriptionsReport, EnrolledPool,
    FabricRegistry, PersonaRoutingPolicy,
};
use ai_personas::local_llm::runtime::load_live_server_state;
use ai_personas::neural::homeostasis::EvolutionProposal;
use ai_personas::neural::tunnel_manager::{detect_tunnel_backends, TunnelAvailability};
use ai_personas::neural::web_handoff::{
    format_atomic_prompt_with_mode, warm_or_launch_surface, AtomicTicketSeed, BrowserLaunchOutcome,
    SurfaceTarget,
};
use ai_personas::neural::workcell::list_tasks_and_consultations;
use ai_personas::protocol::acp::{
    build_loopback_mcp_config, probe_antigravity_usage_zero_token, scan_installed_acp_agents,
    AcpAgentDescriptor,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};

pub const DEFAULT_MCP_GATEWAY_PORT: u16 = 18090;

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
                "gemini_web_tasks" | "gemini_web_chat" => lanes.gemini_tasks_connected_app = true,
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
    pub status: String,
    pub brief: Option<String>,
    pub updated: i64,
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
        entitlements: EntitlementProbeSummary,
        delegated_tasks: Vec<DelegatedTaskRow>,
        delegated_consultations: Vec<DelegatedConsultationRow>,
    },
    WorkcellRefreshed {
        delegated_tasks: Vec<DelegatedTaskRow>,
        delegated_consultations: Vec<DelegatedConsultationRow>,
    },
    WarmBrowserOutcome(BrowserLaunchOutcome),
    ProbeError(String),
}

pub struct StudioFabricState {
    pub workspace_root: Option<PathBuf>,
    pub pools: Vec<EnrolledPool>,
    pub google_lanes: GoogleAiSubLanes,
    pub persona_policies: BTreeMap<String, PersonaRoutingPolicy>,
    pub entitlements: Option<EntitlementProbeSummary>,
    pub delegated_tasks: Vec<DelegatedTaskRow>,
    pub delegated_consultations: Vec<DelegatedConsultationRow>,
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
    pub workcell_probing: bool,
    workcell_refresh_queued: bool,
    tx: Sender<FabricProbeEvent>,
    rx: Receiver<FabricProbeEvent>,
}

impl Default for StudioFabricState {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            workspace_root: None,
            pools: Vec::new(),
            google_lanes: GoogleAiSubLanes::default(),
            persona_policies: BTreeMap::new(),
            entitlements: None,
            delegated_tasks: Vec::new(),
            delegated_consultations: Vec::new(),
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
            workcell_probing: false,
            workcell_refresh_queued: false,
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
        std::thread::spawn(move || match warm_or_launch_surface(surface) {
            Ok(outcome) => {
                let _ = tx.send(FabricProbeEvent::WarmBrowserOutcome(outcome));
            }
            Err(err) => {
                let _ = tx.send(FabricProbeEvent::ProbeError(err));
            }
        });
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
        std::thread::spawn(move || {
            let (delegated_tasks, delegated_consultations) = workspace_root
                .as_deref()
                .map(read_workspace_workcell_snapshot)
                .unwrap_or_default();
            match FabricRegistry::open_default().and_then(|r| {
                let report = discover_and_enroll_logged_in_subscriptions(&r);
                let pools = r.list_pools()?;
                Ok((pools, report))
            }) {
                Ok((pools, report)) => {
                    let entitlements = probe_entitlements_sync(port, &token, report);
                    let _ = tx.send(FabricProbeEvent::Refreshed {
                        pools,
                        entitlements,
                        delegated_tasks,
                        delegated_consultations,
                    });
                }
                Err(err) => {
                    let _ = tx.send(FabricProbeEvent::ProbeError(err));
                }
            }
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

    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        let mut rerun_workcell = false;
        while let Ok(ev) = self.rx.try_recv() {
            changed = true;
            match ev {
                FabricProbeEvent::Refreshed {
                    pools,
                    entitlements,
                    delegated_tasks,
                    delegated_consultations,
                } => {
                    self.probing = false;
                    self.google_lanes = GoogleAiSubLanes::from_pools(&pools);
                    let has_gemini_pool = pools.iter().any(|p| {
                        matches!(p.surface.as_str(), "gemini_web_tasks" | "gemini_web_chat")
                    });
                    if entitlements.google_oauth_signed_in && !has_gemini_pool {
                        self.google_lanes.gemini_tasks_connected_app = true;
                    }
                    self.pools = pools;
                    self.entitlements = Some(entitlements);
                    self.delegated_tasks = delegated_tasks;
                    self.delegated_consultations = delegated_consultations;
                    self.last_error = None;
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
                FabricProbeEvent::WarmBrowserOutcome(outcome) => {
                    self.last_browser_outcome = Some(outcome);
                }
                FabricProbeEvent::ProbeError(err) => {
                    self.probing = false;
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

pub fn read_workspace_workcell_snapshot(
    workspace_root: &Path,
) -> (Vec<DelegatedTaskRow>, Vec<DelegatedConsultationRow>) {
    let Ok(db) = crate::desktop::neural::data::open(workspace_root) else {
        return (Vec::new(), Vec::new());
    };
    let Ok(payload) = list_tasks_and_consultations(&db, None) else {
        return (Vec::new(), Vec::new());
    };
    let tasks = payload["tasks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| {
            Some(DelegatedTaskRow {
                task_id: v["task_id"].as_str()?.to_owned(),
                work: v["work"].as_str().unwrap_or_default().to_owned(),
                actor: v["actor"].as_str().unwrap_or_default().to_owned(),
                surface: v["surface"].as_str().unwrap_or_default().to_owned(),
                status: v["status"].as_str().unwrap_or_default().to_owned(),
                brief: v["brief"].as_str().map(str::to_owned),
                updated: v["updated"].as_i64().unwrap_or(0),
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

pub fn render_fabric_summary_panel(ui: &mut eframe::egui::Ui, state: &mut StudioFabricState) {
    use eframe::egui::{self, RichText};
    if state.poll() {
        ui.ctx().request_repaint();
    }
    egui::Frame::group(ui.style()).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.strong("Subscription & Workcell Fabric");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let label = if state.probing { "Probing…" } else { "Refresh" };
                if ui
                    .add_enabled(!state.probing, egui::Button::new(label))
                    .clicked()
                {
                    state.refresh_async();
                }
                ui.label(
                    RichText::new(format!("{} pools active", state.active_pool_count())).small(),
                );
            });
        });
        if let Some(err) = &state.last_error {
            ui.colored_label(ui.visuals().error_fg_color, format!("Fabric error: {err}"));
        }
        ui.separator();
        let mut confidential = state.confidential_workspace;
        if ui
            .checkbox(
                &mut confidential,
                "Confidential workspace (exclude consumer subscription plans)",
            )
            .changed()
        {
            state.set_confidential_workspace(confidential);
        }
        let mut gemini_on = state.google_lanes.gemini_tasks_connected_app;
        let mut acp_on = state.google_lanes.antigravity_acp
            || state.pools.iter().any(|p| {
                p.enabled
                    && matches!(
                        p.surface.as_str(),
                        "codex" | "claude" | "claude_subscription" | "opencode"
                    )
            });
        ui.horizontal_wrapped(|ui| {
            if ui
                .checkbox(&mut gemini_on, "Gemini Browser Tasks & Chat (default on)")
                .changed()
            {
                state.google_lanes.gemini_tasks_connected_app = gemini_on;
                for p in &mut state.pools {
                    if matches!(p.surface.as_str(), "gemini_web_tasks" | "gemini_web_chat") {
                        p.enabled = gemini_on;
                    }
                }
                std::thread::spawn(move || {
                    if let Ok(reg) = FabricRegistry::open_default() {
                        let _ = reg.set_surface_enabled("gemini_web_tasks", gemini_on);
                        let _ = reg.set_surface_enabled("gemini_web_chat", gemini_on);
                    }
                });
            }
            if ui
                .checkbox(&mut acp_on, "ACP Specialist Harness (default on)")
                .changed()
            {
                state.google_lanes.antigravity_acp = acp_on;
                for p in &mut state.pools {
                    if matches!(
                        p.surface.as_str(),
                        "antigravity" | "codex" | "claude" | "claude_subscription" | "opencode"
                    ) {
                        p.enabled = acp_on;
                    }
                }
                std::thread::spawn(move || {
                    if let Ok(reg) = FabricRegistry::open_default() {
                        for surf in [
                            "antigravity",
                            "codex",
                            "claude",
                            "claude_subscription",
                            "opencode",
                        ] {
                            let _ = reg.set_surface_enabled(surf, acp_on);
                        }
                    }
                });
            }
        });
        let mcp_url = state
            .entitlements
            .as_ref()
            .map(|e| e.mcp_gateway_url.clone())
            .unwrap_or_else(|| format!("http://127.0.0.1:{}/mcp", state.mcp_gateway_port));
        ui.horizontal_wrapped(|ui| {
            let (badge, color) = if state.mcp_gateway_live {
                ("MCP LIVE", egui::Color32::from_rgb(76, 175, 80))
            } else {
                ("MCP STARTING", egui::Color32::from_rgb(230, 170, 50))
            };
            ui.colored_label(color, RichText::new(badge).strong().small());
            ui.monospace(&mcp_url);
            if ui.button("Copy MCP URL").clicked() {
                ui.ctx().copy_text(mcp_url.clone());
            }
            if ui.button("Launch Gemini Task").clicked() {
                state.launch_warm_browser_async(SurfaceTarget::GeminiTasks);
            }
            if ui.button("Launch Gemini Chat").clicked() {
                state.launch_warm_browser_async(SurfaceTarget::GeminiChat);
            }
        });
        if !state.pools.is_empty() {
            ui.separator();
            ui.label(
                RichText::new(format!(
                    "Signed-in Subscriptions & Models ({})",
                    state.pools.len()
                ))
                .strong()
                .small(),
            );
            for pool in &state.pools {
                let model_info = pool
                    .default_model
                    .as_deref()
                    .filter(|m| !m.is_empty())
                    .map(|m| format!(" · model: {m}"))
                    .unwrap_or_default();
                let status = if pool.enabled { "active" } else { "disabled" };
                ui.small(format!(
                    "[{status}] {} ({}){} — {}",
                    pool.label,
                    pool.account_hint,
                    model_info,
                    pool.role.as_str()
                ));
            }
        }
        if !state.delegated_tasks.is_empty() {
            ui.separator();
            ui.label(
                RichText::new(format!(
                    "Delegated Workcell Tasks ({} active / {} total)",
                    state.active_delegated_task_count(),
                    state.delegated_tasks.len()
                ))
                .strong()
                .small(),
            );
            let mut pending_launch: Option<SurfaceTarget> = None;
            for task in state.delegated_tasks.iter().take(8) {
                let mode = if task.surface.contains("chat") {
                    "chat"
                } else {
                    "task"
                };
                ui.horizontal_wrapped(|ui| {
                    ui.small(format!(
                        "{} [{}] · {} via {}",
                        task.task_id, task.status, task.actor, task.surface
                    ));
                    if ui.small_button("Copy @AI-Personas Prompt").clicked() {
                        ui.ctx().copy_text(format_atomic_prompt_with_mode(
                            &task.task_id,
                            mode,
                            None,
                        ));
                    }
                    if ui.small_button("Open Gemini").clicked() {
                        pending_launch = Some(if mode == "chat" {
                            SurfaceTarget::GeminiChat
                        } else {
                            SurfaceTarget::GeminiTasks
                        });
                    }
                });
            }
            if let Some(target) = pending_launch {
                state.launch_warm_browser_async(target);
            }
        }
        if !state.delegated_consultations.is_empty() {
            ui.separator();
            ui.label(
                RichText::new(format!(
                    "Live Persona Consultations ({} pending / {} total)",
                    state.pending_consultation_count(),
                    state.delegated_consultations.len()
                ))
                .strong()
                .small(),
            );
            for cons in state.delegated_consultations.iter().take(6) {
                ui.small(format!(
                    "{} [{}] -> {}: {}",
                    cons.consultation_id,
                    cons.status,
                    cons.target_actor,
                    cons.question.as_deref().unwrap_or("(question)")
                ));
            }
        }
        if !state.pending_proposals.is_empty() {
            ui.separator();
            ui.label(
                RichText::new(format!(
                    "Pending Forge proposals ({})",
                    state.pending_forge_proposals
                ))
                .strong()
                .small(),
            );
            for prop in &state.pending_proposals {
                ui.small(format!(
                    "{} — {} ({})",
                    prop.rfc_id, prop.proposed_action, prop.source_organ
                ));
            }
        }
    });
}
