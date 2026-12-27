//! 5-Phase Deterministic Atomic Bootstrap FSM (`PersonaBootstrapFsm`).

use crate::colab_cli::{
    default_endpoint_base as default_colab_endpoint_base, probe_colab_server,
    DEFAULT_COLAB_CLI_PORT,
};
use crate::fabric::{
    ConstitutionalRole, EnrolledPool, FabricRegistry, PoolHealthState, QuotaPoolId,
};
use crate::local_llm::{
    default_endpoint_base as default_local_endpoint_base, probe_server as probe_local_llm_server,
    DEFAULT_LOCAL_LLM_PORT,
};
use crate::neural::{
    mcp_gateway::{spawn_mcp_gateway, McpGatewayConfig, McpGatewayHandle},
    store::Store,
    web_handoff::{warm_or_launch_surface, BrowserLaunchOutcome, SurfaceTarget},
    workcell,
};
use crate::protocol::acp::{
    probe_antigravity_usage_zero_token, scan_installed_acp_agents,
    write_workspace_agents_mcp_config,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BootstrapPhase {
    Cold,
    StorageAndGatewayBound,
    SustainingBrainReady,
    HarnessesAndBrowserWarmed,
    PersonaAwake,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootstrapPhaseTrace {
    pub from: BootstrapPhase,
    pub to: BootstrapPhase,
    pub elapsed_ms: u64,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SustainingBrainSource {
    ColabLoopback {
        endpoint_base: String,
        model: Option<String>,
        busy_but_alive: bool,
    },
    LocalLlmLoopback {
        endpoint_base: String,
        model: Option<String>,
    },
    RemoteOrApiDirectWire {
        pool_id: Option<QuotaPoolId>,
        label: String,
        env_key: Option<String>,
    },
    AcpStdioHarness {
        agent_id: String,
        label: String,
    },
    DegradedNoWire {
        reason: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AtomicBootstrapConfig {
    pub workspace_root: PathBuf,
    pub mcp_port: u16,
    pub public_base_url: Option<String>,
    pub allowed_public_hosts: Vec<String>,
    pub colab_endpoint_base: String,
    pub local_llm_endpoint_base: String,
    pub probe_timeout_ms: u64,
    pub write_mcp_config: bool,
    pub mcp_lease_token: Option<String>,
    pub prewarm_gemini_browser: bool,
    pub probe_workcells: bool,
    /// Optional isolated `fabric.sqlite` path (used by `canary-verify` so shadow canaries
    /// never mutate the user's live `~/.local/share/ai-personas/fabric.sqlite`).
    #[serde(default)]
    pub isolated_fabric_db: Option<PathBuf>,
}

impl AtomicBootstrapConfig {
    pub fn for_workspace(workspace_root: impl Into<PathBuf>, mcp_port: u16) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            mcp_port,
            public_base_url: None,
            allowed_public_hosts: Vec::new(),
            colab_endpoint_base: default_colab_endpoint_base(DEFAULT_COLAB_CLI_PORT),
            local_llm_endpoint_base: default_local_endpoint_base(DEFAULT_LOCAL_LLM_PORT),
            probe_timeout_ms: 1_500,
            write_mcp_config: true,
            mcp_lease_token: None,
            prewarm_gemini_browser: false,
            probe_workcells: true,
            isolated_fabric_db: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WireReadiness {
    pub pool_id: QuotaPoolId,
    pub label: String,
    pub role: ConstitutionalRole,
    pub health: PoolHealthState,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkcellSurfaceProbe {
    pub surface: String,
    pub binary_present: bool,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BootstrapReport {
    pub phase: BootstrapPhase,
    pub workspace_root: PathBuf,
    pub mcp_gateway_port: u16,
    pub mcp_config_path: Option<PathBuf>,
    pub reconciled_expired_tasks: usize,
    pub enrolled_pools: usize,
    pub sustaining_brain: SustainingBrainSource,
    pub browser_prewarmed: bool,
    pub wire_readiness: Vec<WireReadiness>,
    pub workcell_surfaces: Vec<WorkcellSurfaceProbe>,
    pub transitions: Vec<BootstrapPhaseTrace>,
}

pub struct BootstrapRuntime {
    pub report: BootstrapReport,
    pub gateway: McpGatewayHandle,
}

pub struct PersonaBootstrapFsm {
    config: AtomicBootstrapConfig,
    phase: BootstrapPhase,
    started_at: Instant,
    transitions: Vec<BootstrapPhaseTrace>,
    reconciled_expired_tasks: usize,
    pools: Vec<EnrolledPool>,
    gateway: Option<McpGatewayHandle>,
    sustaining_brain: Option<SustainingBrainSource>,
    wire_readiness: Vec<WireReadiness>,
    mcp_config_path: Option<PathBuf>,
    workcell_surfaces: Vec<WorkcellSurfaceProbe>,
    browser_prewarmed: bool,
}

impl PersonaBootstrapFsm {
    pub fn new(config: AtomicBootstrapConfig) -> Self {
        Self {
            config,
            phase: BootstrapPhase::Cold,
            started_at: Instant::now(),
            transitions: Vec::new(),
            reconciled_expired_tasks: 0,
            pools: Vec::new(),
            gateway: None,
            sustaining_brain: None,
            wire_readiness: Vec::new(),
            mcp_config_path: None,
            workcell_surfaces: Vec::new(),
            browser_prewarmed: false,
        }
    }

    pub fn phase(&self) -> BootstrapPhase {
        self.phase
    }

    fn record_transition(&mut self, next: BootstrapPhase, detail: impl Into<String>) {
        let from = self.phase;
        self.phase = next;
        let elapsed_ms = u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.transitions.push(BootstrapPhaseTrace {
            from,
            to: next,
            elapsed_ms,
            detail: detail.into(),
        });
    }

    fn require_phase(&self, expected: BootstrapPhase) -> Result<(), String> {
        if self.phase != expected {
            return Err(format!(
                "invalid bootstrap FSM transition: expected {expected:?}, found {:?}",
                self.phase
            ));
        }
        Ok(())
    }

    pub async fn advance_storage_and_gateway(&mut self) -> Result<(), String> {
        self.require_phase(BootstrapPhase::Cold)?;
        let db_path = self.config.workspace_root.join("neural.sqlite");
        let mut store = if db_path.is_file() {
            Store::open(&self.config.workspace_root)
        } else {
            Store::create(&self.config.workspace_root, |_| Ok(()))
        }
        .map_err(|e| e.to_string())?;
        let reconciled = store
            .transaction(workcell::reconcile_delegated_tasks)
            .map_err(|e| e.to_string())?;
        let isolated_fabric_db = self.config.isolated_fabric_db.clone();
        let pools = tokio::task::spawn_blocking(move || {
            let reg_res = match isolated_fabric_db {
                Some(ref path) => FabricRegistry::open(path),
                None => FabricRegistry::open_default(),
            };
            match reg_res {
                Ok(registry) => {
                    if isolated_fabric_db.is_none() {
                        let _ = crate::fabric::discover_and_enroll_logged_in_subscriptions(
                            &registry,
                        );
                    }
                    registry.list_pools().unwrap_or_default()
                }
                Err(_) => Vec::new(),
            }
        })
        .await
        .unwrap_or_default();
        let bootstrap_token = self
            .config
            .mcp_lease_token
            .clone()
            .filter(|tok| !tok.trim().is_empty())
            .or_else(|| workcell::mint_lease_token().ok().map(|(tok, _)| tok));
        self.config.mcp_lease_token = bootstrap_token.clone();
        let gateway = spawn_mcp_gateway(
            self.config.mcp_port,
            McpGatewayConfig {
                workspace_root: self.config.workspace_root.clone(),
                public_base_url: self.config.public_base_url.clone(),
                allowed_public_hosts: self.config.allowed_public_hosts.clone(),
                bootstrap_bearer_token: bootstrap_token,
            },
        )
        .await?;
        let port = gateway.port();
        self.reconciled_expired_tasks = reconciled;
        self.pools = pools;
        self.gateway = Some(gateway);
        self.record_transition(
            BootstrapPhase::StorageAndGatewayBound,
            format!("bound MCP gateway on port {port}; reconciled={reconciled}"),
        );
        Ok(())
    }

    pub async fn advance_sustaining_brain(&mut self) -> Result<(), String> {
        self.require_phase(BootstrapPhase::StorageAndGatewayBound)?;
        let timeout = Duration::from_millis(self.config.probe_timeout_ms.max(50));

        let colab_res = tokio::time::timeout(
            timeout,
            probe_colab_server(&self.config.colab_endpoint_base),
        )
        .await
        .ok();
        let colab_ready = colab_res
            .as_ref()
            .filter(|s| s.healthy || s.busy_but_alive)
            .map(|s| SustainingBrainSource::ColabLoopback {
                endpoint_base: s.endpoint_base.clone(),
                model: s.active_model.clone().or_else(|| s.served_models.first().cloned()),
                busy_but_alive: s.busy_but_alive,
            });

        let local_res = tokio::time::timeout(
            timeout,
            probe_local_llm_server(&self.config.local_llm_endpoint_base),
        )
        .await
        .ok();
        let local_ready = local_res
            .as_ref()
            .filter(|s| s.healthy)
            .map(|s| SustainingBrainSource::LocalLlmLoopback {
                endpoint_base: s.endpoint_base.clone(),
                model: s.active_model.clone().or_else(|| s.served_models.first().cloned()),
            });

        let env_api_key = detect_direct_wire_env_key();
        let workspace_root = self.config.workspace_root.clone();
        let isolated_fabric_db = self.config.isolated_fabric_db.clone();
        let pools_for_filter = self.pools.clone();
        let (confidential_workspace, acp_harness, eligible_pools) =
            tokio::task::spawn_blocking(move || {
                let confidential = crate::neural::store::open_inspection(&workspace_root)
                    .ok()
                    .and_then(|db| {
                        crate::neural::store::head(&db, "config", "runtime")
                            .ok()
                            .flatten()
                    })
                    .and_then(|rec| {
                        rec.body
                            .get("confidential_workspace")
                            .and_then(serde_json::Value::as_bool)
                    })
                    .unwrap_or(false);
                let registry = match isolated_fabric_db {
                    Some(ref path) => FabricRegistry::open(path).ok(),
                    None => FabricRegistry::open_default().ok(),
                };
                let strict_zero_retention = registry
                    .as_ref()
                    .and_then(|reg| reg.get_routing_strategy().ok())
                    .unwrap_or_default()
                    == crate::fabric::RoutingStrategy::StrictZeroRetention;
                let effective_confidential = confidential || strict_zero_retention;
                let acp = if effective_confidential {
                    None
                } else {
                    let installed = crate::provider::acp::list_installed_acp_brain_agents();
                    let enabled: Vec<_> = installed
                        .into_iter()
                        .filter(|desc| {
                            !registry
                                .as_ref()
                                .is_some_and(|reg| reg.is_surface_explicitly_disabled(&desc.id))
                        })
                        .collect();
                    crate::provider::acp::resolve_acp_brain_agent_from(&enabled, None).map(|desc| {
                        SustainingBrainSource::AcpStdioHarness {
                            agent_id: desc.id,
                            label: desc.display_name,
                        }
                    })
                };
                let eligible_pools: Vec<EnrolledPool> = pools_for_filter
                    .into_iter()
                    .filter(|p| {
                        !registry
                            .as_ref()
                            .is_some_and(|reg| reg.is_surface_explicitly_disabled(&p.surface))
                    })
                    .collect();
                (effective_confidential, acp, eligible_pools)
            })
            .await
            .unwrap_or_else(|_| (false, None, self.pools.clone()));
        let brain = resolve_sustaining_brain_priority(
            colab_ready,
            local_ready,
            &eligible_pools,
            env_api_key.as_deref(),
            acp_harness,
            confidential_workspace,
        );

        let now_unix = u64::try_from(crate::neural::now()).unwrap_or(0);
        let colab_ok = colab_res.as_ref().is_some_and(|s| s.healthy || s.busy_but_alive);
        let local_ok = local_res.as_ref().is_some_and(|s| s.healthy);
        self.wire_readiness = self
            .pools
            .iter()
            .filter(|p| p.enabled)
            .map(|pool| evaluate_pool_readiness(pool, colab_ok, local_ok, now_unix))
            .collect();

        self.sustaining_brain = Some(brain);
        self.record_transition(
            BootstrapPhase::SustainingBrainReady,
            "resolved Tier-1 sustaining brain",
        );
        Ok(())
    }

    pub async fn advance_harnesses_and_browser(&mut self) -> Result<(), String> {
        self.require_phase(BootstrapPhase::SustainingBrainReady)?;
        let addr = self
            .gateway
            .as_ref()
            .ok_or_else(|| "MCP gateway missing".to_owned())?
            .local_addr;
        let local_mcp_url = match addr {
            std::net::SocketAddr::V4(a) => format!("http://{a}/mcp"),
            std::net::SocketAddr::V6(a) => format!("http://[{}]:{}/mcp", a.ip(), a.port()),
        };

        if self.config.write_mcp_config {
            let token = match self.config.mcp_lease_token.clone() {
                Some(t) if !t.trim().is_empty() => t,
                _ => {
                    let (tok, _) = workcell::mint_lease_token().map_err(|e| e.to_string())?;
                    tok
                }
            };
            let path = write_workspace_agents_mcp_config(
                &self.config.workspace_root,
                &local_mcp_url,
                &token,
            )?;
            self.mcp_config_path = Some(path);
        }

        if self.config.probe_workcells {
            self.workcell_surfaces = tokio::task::spawn_blocking(probe_workcell_surfaces_zero_token)
                .await
                .map_err(|e| format!("workcell probe task failed: {e}"))?;
        }

        if self.config.prewarm_gemini_browser {
            self.browser_prewarmed = matches!(
                warm_or_launch_surface(SurfaceTarget::GeminiTasks),
                Ok(BrowserLaunchOutcome::SystemBrowserLaunched { .. }
                    | BrowserLaunchOutcome::ContainerBrowserLaunched { .. })
            );
        }

        self.record_transition(
            BootstrapPhase::HarnessesAndBrowserWarmed,
            format!("mcp_config_written={}", self.mcp_config_path.is_some()),
        );
        Ok(())
    }

    pub fn advance_awake(mut self) -> Result<BootstrapRuntime, String> {
        self.require_phase(BootstrapPhase::HarnessesAndBrowserWarmed)?;
        let gateway = self.gateway.take().ok_or_else(|| "MCP gateway missing".to_owned())?;
        let sustaining_brain = self.sustaining_brain.take().unwrap_or(
            SustainingBrainSource::DegradedNoWire {
                reason: "none".to_owned(),
            },
        );
        self.record_transition(BootstrapPhase::PersonaAwake, "persona awake");
        let report = BootstrapReport {
            phase: self.phase,
            workspace_root: self.config.workspace_root,
            mcp_gateway_port: gateway.port(),
            mcp_config_path: self.mcp_config_path,
            reconciled_expired_tasks: self.reconciled_expired_tasks,
            enrolled_pools: self.pools.len(),
            sustaining_brain,
            browser_prewarmed: self.browser_prewarmed,
            wire_readiness: self.wire_readiness,
            workcell_surfaces: self.workcell_surfaces,
            transitions: self.transitions,
        };
        Ok(BootstrapRuntime { report, gateway })
    }

    pub async fn run(mut self) -> Result<BootstrapRuntime, String> {
        self.advance_storage_and_gateway().await?;
        self.advance_sustaining_brain().await?;
        self.advance_harnesses_and_browser().await?;
        self.advance_awake()
    }
}

fn is_pool_self_hosted_private(pool: &EnrolledPool) -> bool {
    let surface_tier = crate::fabric::PoolSurfaceKind::from_slug(&pool.surface)
        .map(crate::fabric::PoolSurfaceKind::privacy_tier);
    let plan_tier = pool
        .plan_slug
        .as_deref()
        .and_then(|s| s.parse::<crate::fabric::PrivacyTier>().ok());
    let effective = match (surface_tier, plan_tier) {
        (Some(s), Some(p)) => Some(s.min(p)),
        (Some(s), None) => Some(s),
        (None, Some(p)) => Some(p),
        (None, None) => None,
    };
    effective == Some(crate::fabric::PrivacyTier::SelfHostedPrivate)
}

fn resolve_sustaining_brain_priority(
    colab: Option<SustainingBrainSource>,
    local: Option<SustainingBrainSource>,
    pools: &[EnrolledPool],
    env_api_key: Option<&str>,
    acp_harness: Option<SustainingBrainSource>,
    confidential_workspace: bool,
) -> SustainingBrainSource {
    if let Some(c) = colab {
        return c;
    }
    if let Some(l) = local {
        return l;
    }
    if let Some(pool) = pools.iter().find(|p| {
        p.enabled
            && p.role == ConstitutionalRole::DirectWire
            && !matches!(p.surface.as_str(), "colab_cu" | "local")
            && (!confidential_workspace || is_pool_self_hosted_private(p))
    }) {
        return SustainingBrainSource::RemoteOrApiDirectWire {
            pool_id: Some(pool.pool_id.clone()),
            label: pool.label.clone(),
            env_key: if confidential_workspace {
                None
            } else {
                env_api_key.map(str::to_owned)
            },
        };
    }
    if !confidential_workspace {
        if let Some(key_name) = env_api_key {
            return SustainingBrainSource::RemoteOrApiDirectWire {
                pool_id: None,
                label: format!("env:{key_name}"),
                env_key: Some(key_name.to_owned()),
            };
        }
        if let Some(acp) = acp_harness {
            return acp;
        }
    }
    SustainingBrainSource::DegradedNoWire {
        reason: "no reachable Colab (:18081), Local LLM (:18080), enrolled DirectWire, API key, or installed StdioAcp harness".to_owned(),
    }
}

fn detect_direct_wire_env_key() -> Option<String> {
    for key in ["GEMINI_API_KEY", "GOOGLE_API_KEY", "OPENAI_API_KEY", "ANTHROPIC_API_KEY", "OPENROUTER_API_KEY"] {
        if std::env::var(key).is_ok_and(|v| !v.trim().is_empty()) {
            return Some(key.to_owned());
        }
    }
    None
}

pub async fn run_bootstrap_dag(
    workspace_root: &Path,
    mcp_port: u16,
    public_base_url: Option<String>,
    allowed_public_hosts: Vec<String>,
) -> Result<BootstrapRuntime, String> {
    let mut cfg = AtomicBootstrapConfig::for_workspace(workspace_root, mcp_port);
    cfg.public_base_url = public_base_url;
    cfg.allowed_public_hosts = allowed_public_hosts;
    PersonaBootstrapFsm::new(cfg).run().await
}

fn evaluate_pool_readiness(
    pool: &EnrolledPool,
    colab_ok: bool,
    local_ok: bool,
    now_unix: u64,
) -> WireReadiness {
    let health = if !pool.enabled {
        PoolHealthState::Unauthenticated
    } else if pool.surface == "colab_cu" && !colab_ok {
        PoolHealthState::Disconnected {
            since_unix: now_unix,
            reason: "Colab loopback unreachable during bootstrap".to_owned(),
        }
    } else if pool.surface == "local" && !local_ok {
        PoolHealthState::Disconnected {
            since_unix: now_unix,
            reason: "Local LLM loopback unreachable during bootstrap".to_owned(),
        }
    } else {
        PoolHealthState::Healthy
    };
    WireReadiness {
        pool_id: pool.pool_id.clone(),
        label: pool.label.clone(),
        role: pool.role,
        health,
    }
}

pub fn probe_workcell_surfaces_zero_token() -> Vec<WorkcellSurfaceProbe> {
    let mut out = Vec::new();
    let agents = scan_installed_acp_agents();
    for agent in agents {
        if agent.id == "antigravity" && agent.installed {
            match probe_antigravity_usage_zero_token() {
                Ok(snap) => {
                    let pct = snap
                        .remaining_fraction
                        .map(|f| format!("{:.0}% remaining", f * 100.0))
                        .unwrap_or_else(|| "ready".to_owned());
                    out.push(WorkcellSurfaceProbe {
                        surface: agent.id,
                        binary_present: true,
                        detail: pct,
                    });
                    continue;
                }
                Err(err) => {
                    out.push(WorkcellSurfaceProbe {
                        surface: agent.id,
                        binary_present: true,
                        detail: err,
                    });
                    continue;
                }
            }
        }
        out.push(WorkcellSurfaceProbe {
            surface: agent.id.clone(),
            binary_present: agent.installed,
            detail: if agent.installed {
                format!("{} detected", agent.display_name)
            } else {
                format!("{} not found in PATH", agent.bin)
            },
        });
    }
    out
}

pub fn resolve_ready_persona_wires(
    persona_policies: &BTreeMap<String, (Option<QuotaPoolId>, Vec<QuotaPoolId>)>,
    readiness: &[WireReadiness],
) -> BTreeMap<String, QuotaPoolId> {
    let healthy_direct: BTreeSet<&QuotaPoolId> = readiness
        .iter()
        .filter(|r| {
            r.role == ConstitutionalRole::DirectWire && matches!(r.health, PoolHealthState::Healthy)
        })
        .map(|r| &r.pool_id)
        .collect();
    let mut resolved = BTreeMap::new();
    for (persona, (primary, fallbacks)) in persona_policies {
        if let Some(p) = primary {
            if healthy_direct.contains(p) {
                resolved.insert(persona.clone(), p.clone());
                continue;
            }
        }
        if let Some(fb) = fallbacks.iter().find(|f| healthy_direct.contains(*f)) {
            resolved.insert(persona.clone(), fb.clone());
        }
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sustaining_brain_falls_back_to_acp_stdio_harness_unless_confidential() {
        let acp = SustainingBrainSource::AcpStdioHarness {
            agent_id: "opencode".to_owned(),
            label: "OpenCode ACP".to_owned(),
        };
        let picked = resolve_sustaining_brain_priority(
            None,
            None,
            &[],
            None,
            Some(acp.clone()),
            false,
        );
        assert_eq!(picked, acp);

        let confidential = resolve_sustaining_brain_priority(
            None,
            None,
            &[],
            None,
            Some(acp),
            true,
        );
        assert!(matches!(
            confidential,
            SustainingBrainSource::DegradedNoWire { .. }
        ));
    }

    #[test]
    fn confidential_sustaining_brain_filters_cloud_pools_and_cloud_env_keys() {
        let cloud_pool = EnrolledPool {
            pool_id: QuotaPoolId::new("openai", "platform_api", "acct1"),
            vendor: "openai".to_owned(),
            surface: "platform_api".to_owned(),
            role: ConstitutionalRole::DirectWire,
            label: "OpenAI API".to_owned(),
            account_hint: "acct1".to_owned(),
            endpoint: None,
            default_model: Some("gpt-5.4".to_owned()),
            plan_slug: Some("paid_api_zero_retention".to_owned()),
            monthly_list_usd: None,
            included_units: None,
            enabled: true,
            updated_unix: 1,
        };
        let consumer_remote = EnrolledPool {
            pool_id: QuotaPoolId::new("compute", "remote", "gpu_consumer"),
            vendor: "compute".to_owned(),
            surface: "remote".to_owned(),
            role: ConstitutionalRole::DirectWire,
            label: "Consumer Remote".to_owned(),
            account_hint: "gpu_consumer".to_owned(),
            endpoint: Some("https://192.0.2.10:8443/v1".to_owned()),
            default_model: None,
            plan_slug: Some("consumer_plan".to_owned()),
            monthly_list_usd: None,
            included_units: None,
            enabled: true,
            updated_unix: 1,
        };
        let private_remote = EnrolledPool {
            pool_id: QuotaPoolId::new("compute", "remote", "gpu_private"),
            vendor: "compute".to_owned(),
            surface: "remote".to_owned(),
            role: ConstitutionalRole::DirectWire,
            label: "Private Remote GPU".to_owned(),
            account_hint: "gpu_private".to_owned(),
            endpoint: Some("https://192.0.2.11:8443/v1".to_owned()),
            default_model: None,
            plan_slug: Some("self_hosted_private".to_owned()),
            monthly_list_usd: None,
            included_units: None,
            enabled: true,
            updated_unix: 1,
        };

        let degraded = resolve_sustaining_brain_priority(
            None,
            None,
            &[cloud_pool.clone(), consumer_remote.clone()],
            Some("OPENAI_API_KEY"),
            None,
            true,
        );
        assert!(matches!(
            degraded,
            SustainingBrainSource::DegradedNoWire { .. }
        ));

        let selected_private = resolve_sustaining_brain_priority(
            None,
            None,
            &[cloud_pool, consumer_remote, private_remote.clone()],
            Some("OPENAI_API_KEY"),
            None,
            true,
        );
        assert_eq!(
            selected_private,
            SustainingBrainSource::RemoteOrApiDirectWire {
                pool_id: Some(private_remote.pool_id),
                label: "Private Remote GPU".to_owned(),
                env_key: None,
            }
        );
    }
}
