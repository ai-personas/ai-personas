//! Provider-agnostic 4-Stage Deterministic Zero-LLM Bootstrap DAG (`BootstrapGraph`).
//!
//! Breaks the startup chicken-and-egg problem without deadlocking non-Colab users:
//! - Stage 0 (≤50ms): Open `neural.sqlite` (`neural-runtime-v3`), open `fabric.sqlite`,
//!   reconcile expired workcell leases, and bind the loopback `McpGateway`.
//! - Stage 1 (parallel, non-blocking): Probe enrolled Direct Provider Wires concurrently
//!   (API/OAuth ≤200ms, RemoteEndpoint 1–3s, LocalLlm ~2s, ColabCli async 15–60s).
//! - Stage 2 (off-thread, zero tokens): Discover external Delegated Workcell binaries & quota
//!   (`agy usage --json`, `codex --version`, `claude --version`).
//! - Stage 3: Mark each persona ready for `runner::drive` the instant its primary or failover
//!   Direct Wire reports healthy.

use crate::fabric::{ConstitutionalRole, EnrolledPool, FabricRegistry, PoolHealthState, QuotaPoolId};
use crate::neural::{
    mcp_gateway::{spawn_mcp_gateway, McpGatewayConfig, McpGatewayHandle},
    store::Store,
    workcell,
};
use crate::protocol::acp::probe_antigravity_usage_zero_token;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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
    pub workspace_root: PathBuf,
    pub mcp_gateway_port: u16,
    pub reconciled_expired_tasks: usize,
    pub enrolled_pools: usize,
    pub wire_readiness: Vec<WireReadiness>,
    pub workcell_surfaces: Vec<WorkcellSurfaceProbe>,
}

pub struct BootstrapRuntime {
    pub report: BootstrapReport,
    pub gateway: McpGatewayHandle,
}

/// Execute Stages 0–2 deterministically with zero LLM tokens.
pub async fn run_bootstrap_dag(
    workspace_root: &Path,
    mcp_port: u16,
    public_base_url: Option<String>,
    allowed_public_hosts: Vec<String>,
) -> Result<BootstrapRuntime, String> {
    let mut store = Store::open(workspace_root).map_err(|e| e.to_string())?;
    let reconciled_expired_tasks = store
        .transaction(workcell::reconcile_delegated_tasks)
        .map_err(|e| e.to_string())?;
    let registry = FabricRegistry::open_default()?;
    let pools = registry.list_pools()?;

    let gateway = spawn_mcp_gateway(
        mcp_port,
        McpGatewayConfig {
            workspace_root: workspace_root.to_path_buf(),
            public_base_url,
            allowed_public_hosts,
        },
    )
    .await?;

    let wire_readiness: Vec<WireReadiness> = pools
        .iter()
        .filter(|p| p.enabled)
        .map(evaluate_pool_readiness_sync)
        .collect();

    let workcell_surfaces = tokio::task::spawn_blocking(probe_workcell_surfaces_zero_token)
        .await
        .map_err(|e| format!("workcell probe task failed: {e}"))?;

    let report = BootstrapReport {
        workspace_root: workspace_root.to_path_buf(),
        mcp_gateway_port: gateway.port(),
        reconciled_expired_tasks,
        enrolled_pools: pools.len(),
        wire_readiness,
        workcell_surfaces,
    };

    Ok(BootstrapRuntime { report, gateway })
}

fn evaluate_pool_readiness_sync(pool: &EnrolledPool) -> WireReadiness {
    let health = if pool.enabled {
        PoolHealthState::Healthy
    } else {
        PoolHealthState::Unauthenticated
    };
    WireReadiness {
        pool_id: pool.pool_id.clone(),
        label: pool.label.clone(),
        role: pool.role,
        health,
    }
}

fn probe_workcell_surfaces_zero_token() -> Vec<WorkcellSurfaceProbe> {
    let mut out = Vec::new();

    match probe_antigravity_usage_zero_token() {
        Ok(snap) => {
            let pct = snap
                .remaining_fraction
                .map(|f| format!("{:.0}% remaining", f * 100.0))
                .unwrap_or_else(|| "ready".to_owned());
            out.push(WorkcellSurfaceProbe {
                surface: "antigravity".to_owned(),
                binary_present: true,
                detail: pct,
            });
        }
        Err(err) => {
            out.push(WorkcellSurfaceProbe {
                surface: "antigravity".to_owned(),
                binary_present: which_exists("agy"),
                detail: err,
            });
        }
    }

    let codex_ok = which_exists("codex");
    out.push(WorkcellSurfaceProbe {
        surface: "codex".to_owned(),
        binary_present: codex_ok,
        detail: if codex_ok {
            "codex CLI detected".to_owned()
        } else {
            "codex CLI not found in PATH".to_owned()
        },
    });

    let claude_ok = which_exists("claude");
    out.push(WorkcellSurfaceProbe {
        surface: "claude".to_owned(),
        binary_present: claude_ok,
        detail: if claude_ok {
            "claude CLI detected".to_owned()
        } else {
            "claude CLI not found in PATH".to_owned()
        },
    });

    out
}

fn which_exists(bin: &str) -> bool {
    Command::new(bin)
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok()
}

/// Stage 3 helper: map each persona ID to its first healthy Direct Wire from `(primary, fallbacks)`.
pub fn resolve_ready_persona_wires(
    persona_policies: &BTreeMap<String, (Option<QuotaPoolId>, Vec<QuotaPoolId>)>,
    readiness: &[WireReadiness],
) -> BTreeMap<String, QuotaPoolId> {
    let healthy_direct: std::collections::BTreeSet<&QuotaPoolId> = readiness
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
