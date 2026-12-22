//! Unified Persona Studio Subscription & Workcell Fabric state machine (`src/desktop/fabric.rs`).
//!
//! Replaces single-provider `Choice` / `ProviderRoute` / `WorkspaceRouteKind` assumptions with
//! off-thread `FabricProbeEvent` probing, 4 progressive Source Enrollment Cards (Google AI,
//! OpenAI, Anthropic, Local / Remote / API), per-persona routing policies, Stage pool pills,
//! live workcell consultation cards, and Forge approval drawer state.

use ai_personas::fabric::{EnrolledPool, FabricRegistry, PersonaRoutingPolicy};
use std::collections::BTreeMap;
use std::sync::mpsc::{self, Receiver, Sender};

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

#[derive(Clone, Debug)]
pub enum FabricProbeEvent {
    PoolsLoaded(Vec<EnrolledPool>),
    ProbeError(String),
}

/// Shared non-blocking Studio UI state for both first-run onboarding and Settings.
pub struct StudioFabricState {
    pub pools: Vec<EnrolledPool>,
    pub google_lanes: GoogleAiSubLanes,
    pub persona_policies: BTreeMap<String, PersonaRoutingPolicy>,
    pub last_error: Option<String>,
    pub probing: bool,
    pub pending_forge_proposals: usize,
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
            last_error: None,
            probing: false,
            pending_forge_proposals: 0,
            tx,
            rx,
        }
    }
}

impl StudioFabricState {
    /// Kick off an off-thread refresh of `fabric.sqlite` so `eframe::App::update` stays <16ms.
    pub fn refresh_async(&mut self) {
        if self.probing {
            return;
        }
        self.probing = true;
        let tx = self.tx.clone();
        std::thread::spawn(move || match FabricRegistry::open_default().and_then(|r| r.list_pools()) {
            Ok(pools) => {
                let _ = tx.send(FabricProbeEvent::PoolsLoaded(pools));
            }
            Err(err) => {
                let _ = tx.send(FabricProbeEvent::ProbeError(err));
            }
        });
    }

    /// Drain completed off-thread probe events on the UI thread without blocking.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        while let Ok(ev) = self.rx.try_recv() {
            self.probing = false;
            changed = true;
            match ev {
                FabricProbeEvent::PoolsLoaded(pools) => {
                    self.pools = pools;
                    self.last_error = None;
                }
                FabricProbeEvent::ProbeError(err) => {
                    self.last_error = Some(err);
                }
            }
        }
        changed
    }

    /// Aggregate count for the Stage topbar `N pools active` popover chip.
    pub fn active_pool_count(&self) -> usize {
        self.pools.iter().filter(|p| p.enabled).count()
    }
}
