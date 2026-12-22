//! Unified Persona Studio Subscription & Workcell Fabric state machine (`src/desktop/fabric.rs`).

use ai_personas::colab_cli::runtime::load_live_colab_state;
use ai_personas::fabric::{EnrolledPool, FabricRegistry, PersonaRoutingPolicy};
use ai_personas::neural::homeostasis::EvolutionProposal;
use ai_personas::neural::tunnel_manager::{detect_tunnel_backends, TunnelAvailability};
use ai_personas::neural::web_handoff::{
    warm_or_launch_surface, AtomicTicketSeed, BrowserLaunchOutcome, SurfaceTarget,
};
use ai_personas::protocol::acp::{
    build_loopback_mcp_config, probe_antigravity_usage_zero_token, scan_installed_acp_agents,
    AcpAgentDescriptor,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::mpsc::{self, Receiver, Sender};

pub const DEFAULT_MCP_GATEWAY_PORT: u16 = 18090;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnrollmentCardKind {
    GoogleAi,
    OpenAi,
    Anthropic,
    LocalRemoteApi,
}

#[derive(Clone, Debug)]
pub struct GoogleAiSubLanes {
    pub colab_gpu_tpu: bool,
    pub ai_studio_gdp_credits: bool,
    pub antigravity_cli: bool,
    pub gemini_tasks_connected_app: bool,
}

impl Default for GoogleAiSubLanes {
    fn default() -> Self {
        Self {
            colab_gpu_tpu: true,
            ai_studio_gdp_credits: true,
            antigravity_cli: true,
            gemini_tasks_connected_app: false,
        }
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
pub struct DetectedCreditKey {
    pub env_var: String,
    pub vendor: String,
    pub present: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EntitlementProbeSummary {
    pub colab: ColabProbeStatus,
    pub acp_agents: Vec<AcpAgentDescriptor>,
    pub agy_remaining_fraction: Option<f64>,
    pub detected_credit_keys: Vec<DetectedCreditKey>,
    pub tunnel: TunnelAvailability,
    pub mcp_gateway_url: String,
    pub mcp_pairing_snippet: String,
    pub probed_unix: u64,
}

#[derive(Clone, Debug)]
pub enum FabricProbeEvent {
    Refreshed {
        pools: Vec<EnrolledPool>,
        entitlements: EntitlementProbeSummary,
    },
    WarmBrowserOutcome(BrowserLaunchOutcome),
    ProbeError(String),
}

pub struct StudioFabricState {
    pub pools: Vec<EnrolledPool>,
    pub google_lanes: GoogleAiSubLanes,
    pub persona_policies: BTreeMap<String, PersonaRoutingPolicy>,
    pub entitlements: Option<EntitlementProbeSummary>,
    pub mcp_gateway_port: u16,
    pub mcp_lease_token: String,
    pub confidential_workspace: bool,
    pub pending_proposals: Vec<EvolutionProposal>,
    pub pending_forge_proposals: usize,
    pub last_ticket_seed: Option<AtomicTicketSeed>,
    pub last_browser_outcome: Option<BrowserLaunchOutcome>,
    pub last_error: Option<String>,
    pub probing: bool,
    tx: Sender<FabricProbeEvent>,
    rx: Receiver<FabricProbeEvent>,
}

impl Default for StudioFabricState {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            pools: Vec::new(),
            google_lanes: GoogleAiSubLanes::default(),
            persona_policies: BTreeMap::new(),
            entitlements: None,
            mcp_gateway_port: DEFAULT_MCP_GATEWAY_PORT,
            mcp_lease_token: "<lease-token>".to_owned(),
            confidential_workspace: false,
            pending_proposals: Vec::new(),
            pending_forge_proposals: 0,
            last_ticket_seed: None,
            last_browser_outcome: None,
            last_error: None,
            probing: false,
            tx,
            rx,
        }
    }
}

impl StudioFabricState {
    pub fn set_mcp_gateway(&mut self, port: u16, lease_token: impl Into<String>) {
        self.mcp_gateway_port = port;
        self.mcp_lease_token = lease_token.into();
    }

    pub fn set_confidential_workspace(&mut self, enabled: bool) {
        self.confidential_workspace = enabled;
    }

    pub fn set_pending_proposals(&mut self, proposals: Vec<EvolutionProposal>) {
        self.pending_forge_proposals = proposals.len();
        self.pending_proposals = proposals;
    }

    pub fn prepare_atomic_handoff(
        &mut self,
        task_id: &str,
        actor: &str,
        surface: SurfaceTarget,
        brief: &str,
    ) -> Result<AtomicTicketSeed, String> {
        let seed = AtomicTicketSeed::build(task_id, actor, surface, brief)?;
        self.last_ticket_seed = Some(seed.clone());
        Ok(seed)
    }

    pub fn launch_warm_browser_async(&self, surface: SurfaceTarget) {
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
        std::thread::spawn(move || {
            let entitlements = probe_entitlements_sync(port, &token);
            match FabricRegistry::open_default().and_then(|r| {
                let _ = r.sync_declarative_manifests(None);
                r.list_pools()
            }) {
                Ok(pools) => {
                    let _ = tx.send(FabricProbeEvent::Refreshed {
                        pools,
                        entitlements,
                    });
                }
                Err(err) => {
                    let _ = tx.send(FabricProbeEvent::ProbeError(err));
                }
            }
        });
    }

    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Ok(ev) = self.rx.try_recv() {
            changed = true;
            match ev {
                FabricProbeEvent::Refreshed {
                    pools,
                    entitlements,
                } => {
                    self.probing = false;
                    self.pools = pools;
                    self.entitlements = Some(entitlements);
                    self.last_error = None;
                }
                FabricProbeEvent::WarmBrowserOutcome(outcome) => {
                    self.last_browser_outcome = Some(outcome);
                    self.last_error = None;
                }
                FabricProbeEvent::ProbeError(err) => {
                    self.probing = false;
                    self.last_error = Some(err);
                }
            }
        }
        changed
    }

    pub fn active_pool_count(&self) -> usize {
        self.pools.iter().filter(|p| p.enabled).count()
    }
}

pub fn probe_entitlements_sync(mcp_port: u16, lease_token: &str) -> EntitlementProbeSummary {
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
    let acp_agents = scan_installed_acp_agents();
    let agy_remaining_fraction = if acp_agents.iter().any(|a| a.id == "antigravity" && a.installed) {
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
        acp_agents,
        agy_remaining_fraction,
        detected_credit_keys,
        tunnel,
        mcp_gateway_url: format!("http://127.0.0.1:{mcp_port}/mcp"),
        mcp_pairing_snippet: snippet,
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
                if ui.add_enabled(!state.probing, egui::Button::new(label)).clicked() {
                    state.refresh_async();
                }
                ui.label(RichText::new(format!("{} pools active", state.active_pool_count())).small());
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
        let mcp_url = state
            .entitlements
            .as_ref()
            .map(|e| e.mcp_gateway_url.clone())
            .unwrap_or_else(|| format!("http://127.0.0.1:{}/mcp", state.mcp_gateway_port));
        ui.horizontal_wrapped(|ui| {
            ui.monospace(&mcp_url);
            if ui.button("Copy MCP URL").clicked() {
                ui.ctx().copy_text(mcp_url.clone());
            }
            if ui.button("Warm Gemini Browser").clicked() {
                state.launch_warm_browser_async(SurfaceTarget::GeminiTasks);
            }
        });
        if !state.pending_proposals.is_empty() {
            ui.separator();
            ui.label(RichText::new(format!("Pending Forge proposals ({})", state.pending_forge_proposals)).strong().small());
            for prop in &state.pending_proposals {
                ui.small(format!("{} — {} ({})", prop.rfc_id, prop.proposed_action, prop.source_organ));
            }
        }
    });
}
