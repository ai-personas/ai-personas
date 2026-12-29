//! Shared Persona Studio UI component for Local LLM provider setup:
//! asynchronous hardware profiling (GPU/CPU + unexposed host GPU notices),
//! Studio Hardware Instrument Plate with 2-track VRAM/RAM Readiness Meter,
//! Hugging Face GGUF gallery with live Hub search, community-benchmark &
//! locally measured tok/s provenance, inline recommended model highlight,
//! external loopback server support (Ollama/LM Studio/vLLM/SGLang), 4-stage live
//! download/startup stepper, and structured error recovery.
use super::{design, theme};
use ai_personas::local_llm::{
    self, runtime::LocalServingEngine, AcceleratorKind, ExecutionFit, LocalHardwareProfile,
    LocalModelSpec, LocalServerStatus, ManagedServerState, PullProgress, RankedLocalModel,
    WorkspaceLocalLlmConfig, DEFAULT_LOCAL_LLM_PORT,
};
use eframe::egui::{self, Align, Color32, Pos2, Rect, RichText, Sense, Stroke, Ui, Vec2};
use std::{
    collections::BTreeSet,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
        Arc,
    },
};

const MAX_EXTRA_MODELS: usize = 48;

fn scrub_secrets(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let live = super::colab_ui::cached_live_secrets();
    ai_personas::secret_hygiene::redact_text(input, &live).text
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SortMode {
    Recommended,
    FastestTokS,
    HighestQuality,
    Smallest,
}

struct HydratedMsg {
    seq: u64,
    hw: LocalHardwareProfile,
    status: LocalServerStatus,
    engine: Option<LocalServingEngine>,
    live_state: Option<ManagedServerState>,
}

struct ProbedMsg {
    seq: u64,
    status: LocalServerStatus,
    engine: Option<LocalServingEngine>,
    live_state: Option<ManagedServerState>,
}

enum WorkerMsg {
    Hydrated(Box<HydratedMsg>),
    HardwareRefreshed(Box<LocalHardwareProfile>),
    Probed(Box<ProbedMsg>),
    SearchFinished(String, Result<Vec<LocalModelSpec>, String>),
    PullUpdate(PullProgress),
    StartFinished(Result<Box<ManagedServerState>, String>),
    StopFinished(Result<bool, String>),
}

pub(crate) struct LocalLlmPanel {
    pub hw: LocalHardwareProfile,
    pub hw_ready: bool,
    pub ranked: Vec<RankedLocalModel>,
    pub extra_models: Vec<LocalModelSpec>,
    pub server_status: Option<LocalServerStatus>,
    detected_engine: Option<LocalServingEngine>,
    pub selected_model_id: String,
    pub selected_hf_repo: Option<String>,
    pub selected_hf_file: Option<String>,
    pub endpoint_base: String,
    pub user_edited: bool,
    pub search_query: String,
    pub sort_mode: SortMode,
    pub runnable_only: bool,
    pub busy_pulling: bool,
    pub busy_searching: bool,
    pub busy_stopping: bool,
    pub progress: Option<PullProgress>,
    pub notice: Option<String>,
    pub error: Option<String>,
    busy_refreshing_hw: bool,
    hydrate_started: bool,
    workspace_cfg_applied: bool,
    probe_seq: u64,
    in_flight_probe: bool,
    pending_probe: bool,
    last_search_query: String,
    last_search_ids: BTreeSet<String>,
    probed_once: bool,
    cached_live_state: Option<ManagedServerState>,
    cancel: Arc<AtomicBool>,
    tx: Sender<WorkerMsg>,
    rx: Receiver<WorkerMsg>,
    trending_rx: Option<mpsc::Receiver<Result<Vec<LocalModelSpec>, String>>>,
    trending_refreshing: bool,
    trending_started: bool,
    trending_status: Option<String>,
    show_all_models: bool,
}

impl Drop for LocalLlmPanel {
    fn drop(&mut self) {
        self.cancel_pull();
    }
}

fn placeholder_hardware_profile() -> LocalHardwareProfile {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    LocalHardwareProfile {
        cpu_model: "Detecting CPU…".to_owned(),
        physical_cores: (cores / 2).max(1),
        logical_cores: cores,
        has_avx2: false,
        has_avx512: false,
        has_neon: cfg!(target_arch = "aarch64"),
        ram_total_gb: 0.0,
        ram_available_gb: 0.0,
        gpus: Vec::new(),
        unexposed_host_gpus: Vec::new(),
        gpu_access_hint: None,
        total_vram_gb: 0.0,
        accelerator: AcceleratorKind::Cpu,
        gpu_bandwidth_gb_s: 0.0,
        cpu_bandwidth_gb_s: 0.0,
        estimated_load_watts: 0.0,
        electricity_usd_per_kwh: 0.15,
        estimated_hourly_power_usd: 0.0,
        recommended_rig_label: "Detecting local hardware…".to_owned(),
        runnable_models_note: "Profiling CPU, RAM, and GPU accelerators in the background…".to_owned(),
        capability_tier: "probing".to_owned(),
    }
}

impl LocalLlmPanel {
    /// Zero-subprocess constructor: never blocks startup on hardware probes or server checks.
    /// Hardware & live server state hydrate asynchronously on the first `poll(ctx)` call.
    pub fn new() -> Self {
        let hw = placeholder_hardware_profile();
        let endpoint_base = local_llm::default_endpoint_base(DEFAULT_LOCAL_LLM_PORT);
        let mut extra_models = local_llm::load_cached_dynamic_gguf();
        if extra_models.len() > MAX_EXTRA_MODELS {
            extra_models.truncate(MAX_EXTRA_MODELS);
        }
        let (tx, rx) = mpsc::channel();
        Self {
            hw,
            hw_ready: false,
            ranked: Vec::new(),
            extra_models,
            server_status: None,
            detected_engine: None,
            selected_model_id: String::new(),
            selected_hf_repo: None,
            selected_hf_file: None,
            endpoint_base,
            user_edited: false,
            search_query: String::new(),
            sort_mode: SortMode::Recommended,
            runnable_only: false,
            busy_pulling: false,
            busy_searching: false,
            busy_stopping: false,
            progress: None,
            notice: None,
            error: None,
            busy_refreshing_hw: false,
            hydrate_started: false,
            workspace_cfg_applied: false,
            probe_seq: 0,
            in_flight_probe: false,
            pending_probe: false,
            last_search_query: String::new(),
            last_search_ids: BTreeSet::new(),
            probed_once: false,
            cached_live_state: None,
            cancel: Arc::new(AtomicBool::new(false)),
            tx,
            rx,
            trending_rx: None,
            trending_refreshing: false,
            trending_started: false,
            trending_status: None,
            show_all_models: false,
        }
    }

    pub fn apply_workspace_config(
        &mut self,
        cfg: &WorkspaceLocalLlmConfig,
        active_model: Option<&str>,
    ) {
        self.workspace_cfg_applied = true;
        let endpoint = cfg.endpoint_base.trim();
        self.endpoint_base = if endpoint.is_empty() {
            local_llm::default_endpoint_base(DEFAULT_LOCAL_LLM_PORT)
        } else {
            endpoint.to_owned()
        };

        let active_trimmed = active_model.map(str::trim).filter(|s| !s.is_empty());
        let cfg_repo = cfg
            .hf_repo
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let cfg_file = cfg
            .hf_file
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        match cfg_repo {
            None => {
                self.selected_hf_repo = None;
                self.selected_hf_file = None;
                self.selected_model_id = active_trimmed.unwrap_or("").to_owned();
            }
            Some(repo) => {
                let matched = self
                    .ranked
                    .iter()
                    .find(|m| {
                        active_trimmed.is_some_and(|id| m.spec.model_id == id)
                            && m.spec.hf_repo.eq_ignore_ascii_case(repo)
                            && cfg_file.is_none_or(|f| m.spec.hf_file == f)
                    })
                    .or_else(|| {
                        self.ranked.iter().find(|m| {
                            m.spec.hf_repo.eq_ignore_ascii_case(repo)
                                && cfg_file.is_none_or(|f| m.spec.hf_file == f)
                        })
                    })
                    .map(|m| m.spec.clone());

                if let Some(spec) = matched {
                    self.selected_model_id = spec.model_id;
                    self.selected_hf_repo = Some(spec.hf_repo);
                    self.selected_hf_file = Some(spec.hf_file);
                } else {
                    self.selected_hf_repo = Some(repo.to_owned());
                    self.selected_hf_file = cfg_file.map(ToOwned::to_owned);
                    self.selected_model_id = if let Some(id) = active_trimmed {
                        id.to_owned()
                    } else if let Some(file) = cfg_file {
                        LocalModelSpec::custom_hf(None, repo, file, "Configured Hugging Face GGUF")
                            .model_id
                    } else {
                        format!("hf/{repo}:GGUF")
                    };
                }
            }
        }
        self.server_status = None;
        self.detected_engine = None;
        self.probed_once = false;
        self.probe_seq = self.probe_seq.wrapping_add(1);
    }

    pub fn selected_spec(&self) -> Option<LocalModelSpec> {
        if let Some(m) = self
            .ranked
            .iter()
            .find(|m| m.spec.model_id == self.selected_model_id)
        {
            return Some(m.spec.clone());
        }
        if let (Some(repo), Some(file)) = (&self.selected_hf_repo, &self.selected_hf_file) {
            return Some(LocalModelSpec::custom_hf(
                Some(&self.selected_model_id),
                repo,
                file,
                "Selected Hugging Face GGUF",
            ));
        }
        None
    }

    pub fn is_selected_running(&self) -> bool {
        let selected = self.selected_model_id.trim();
        if selected.is_empty() {
            return false;
        }
        self.server_status.as_ref().is_some_and(|st| {
            st.healthy
                && (st.active_model.as_deref() == Some(selected)
                    || st.served_models.iter().any(|m| m == selected))
        })
    }

    pub fn rebuild_ranked(&mut self) {
        if !self.hw_ready {
            return;
        }
        let active = self
            .server_status
            .as_ref()
            .filter(|s| s.healthy)
            .and_then(|s| s.active_model.as_deref())
            .or_else(|| self.cached_live_state.as_ref().map(|s| s.model_id.as_str()));
        self.ranked = local_llm::rank_models_for_hardware(&self.hw, &self.extra_models, active);
        sanitize_local_suggested_best(&mut self.ranked);
    }

    pub fn select_model(&mut self, spec: &LocalModelSpec) {
        self.selected_model_id = spec.model_id.clone();
        self.selected_hf_repo = Some(spec.hf_repo.clone());
        self.selected_hf_file = Some(spec.hf_file.clone());
    }

    fn select_model_from_user(&mut self, spec: &LocalModelSpec) {
        self.select_model(spec);
        self.user_edited = true;
    }

    fn select_external_model_from_user(&mut self, model_id: String) {
        self.selected_model_id = model_id;
        self.selected_hf_repo = None;
        self.selected_hf_file = None;
        self.user_edited = true;
    }

    fn is_non_managed_endpoint(&self) -> bool {
        let Ok(norm) = local_llm::normalize_loopback_endpoint_base(&self.endpoint_base) else {
            return false;
        };
        if let Some(st) = &self.server_status {
            if st.managed {
                return false;
            }
            if st.healthy && !st.managed {
                return true;
            }
        }
        if let Some(live) = &self.cached_live_state {
            if local_llm::endpoint_matches_managed(live, &norm) {
                return false;
            }
        }
        let Ok(parsed) = url::Url::parse(&norm) else {
            return false;
        };
        let port = parsed
            .port_or_known_default()
            .unwrap_or(DEFAULT_LOCAL_LLM_PORT);
        let path = parsed.path().trim_end_matches('/');
        port != DEFAULT_LOCAL_LLM_PORT || path != "/v1"
    }

    /// Zero-subprocess keystroke handler: never spawns `ps`/`tasklist` while the user types.
    fn on_endpoint_edited(&mut self) {
        self.user_edited = true;
        self.server_status = None;
        self.detected_engine = None;
        self.probe_seq = self.probe_seq.wrapping_add(1);
        if self.is_non_managed_endpoint() {
            let had_hf = self.selected_hf_repo.is_some() || self.selected_hf_file.is_some();
            self.selected_hf_repo = None;
            self.selected_hf_file = None;
            if had_hf && self.selected_model_id.trim().starts_with("hf/") {
                self.selected_model_id.clear();
            }
        }
    }

    fn start_background_hydration(&mut self, ctx: &egui::Context) {
        if self.hydrate_started {
            return;
        }
        self.hydrate_started = true;
        self.probed_once = true;
        self.probe_seq = self.probe_seq.wrapping_add(1);
        let seq = self.probe_seq;
        let requested_endpoint = self.endpoint_base.clone();
        let keep_endpoint = self.workspace_cfg_applied || self.user_edited;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let hw = LocalHardwareProfile::detect_cached();
            let live_state = local_llm::load_live_server_state();
            let probe_target = if keep_endpoint {
                requested_endpoint
            } else {
                live_state
                    .as_ref()
                    .map(|s| s.endpoint_base.clone())
                    .unwrap_or(requested_endpoint)
            };
            let status = local_llm::probe_server_blocking(&probe_target);
            let engine = status.healthy.then(|| status.detected_engine());
            let final_live = status.state.clone().or(live_state);
            let _ = tx.send(WorkerMsg::Hydrated(Box::new(HydratedMsg {
                seq,
                hw,
                status,
                engine,
                live_state: final_live,
            })));
            ctx.request_repaint();
        });
    }

    pub fn trigger_hw_refresh(&mut self, ctx: &egui::Context) {
        if !self.busy_refreshing_hw {
            self.busy_refreshing_hw = true;
            let tx = self.tx.clone();
            let ctx_hw = ctx.clone();
            std::thread::spawn(move || {
                let hw = LocalHardwareProfile::detect();
                let _ = tx.send(WorkerMsg::HardwareRefreshed(Box::new(hw)));
                ctx_hw.request_repaint();
            });
        }
        self.trigger_probe(ctx);
    }

    pub fn trigger_probe(&mut self, ctx: &egui::Context) {
        self.probed_once = true;
        self.probe_seq = self.probe_seq.wrapping_add(1);
        if self.in_flight_probe {
            self.pending_probe = true;
            return;
        }
        self.in_flight_probe = true;
        self.pending_probe = false;
        let seq = self.probe_seq;
        let endpoint = self.endpoint_base.clone();
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let status = local_llm::probe_server_blocking(&endpoint);
            let engine = status.healthy.then(|| status.detected_engine());
            let live_state = status
                .state
                .clone()
                .or_else(local_llm::load_live_server_state);
            let _ = tx.send(WorkerMsg::Probed(Box::new(ProbedMsg {
                seq,
                status,
                engine,
                live_state,
            })));
            ctx.request_repaint();
        });
    }

    pub fn trigger_trending_refresh(&mut self, ctx: &egui::Context) {
        self.trending_started = true;
        if self.trending_refreshing {
            return;
        }
        self.trending_refreshing = true;
        let (tx, rx) = mpsc::channel();
        self.trending_rx = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())
                .and_then(|rt| {
                    rt.block_on(async move {
                        local_llm::discover_trending_huggingface_gguf(14).await
                    })
                });
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }

    pub fn trigger_hf_search(&mut self, ctx: &egui::Context) {
        if self.busy_searching {
            return;
        }
        let query = self.search_query.trim().to_owned();
        if query.is_empty() {
            return;
        }
        self.busy_searching = true;
        self.error = None;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let query_for_msg = query.clone();
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())
                .and_then(|rt| {
                    rt.block_on(async move {
                        let cleaned = strip_hf_prefix(&query);
                        if cleaned.contains('/') && !cleaned.contains(char::is_whitespace) {
                            local_llm::inspect_huggingface_repo(cleaned).await
                        } else {
                            local_llm::search_huggingface_gguf(&query, 8).await
                        }
                    })
                });
            let _ = tx.send(WorkerMsg::SearchFinished(query_for_msg, result));
            ctx.request_repaint();
        });
    }

    pub fn trigger_pull_and_start(&mut self, ctx: &egui::Context) {
        if self.busy_pulling {
            return;
        }
        let norm_endpoint = match local_llm::normalize_loopback_endpoint_base(&self.endpoint_base) {
            Ok(norm) => norm,
            Err(err) => {
                self.error = Some(err);
                return;
            }
        };
        let Some(spec) = self.selected_spec() else {
            self.error = Some(
                "Select a Hugging Face GGUF model from the gallery first (or connect to an external loopback server)."
                    .into(),
            );
            return;
        };
        let port = url::Url::parse(&norm_endpoint)
            .ok()
            .and_then(|u| u.port())
            .unwrap_or(DEFAULT_LOCAL_LLM_PORT);
        self.busy_pulling = true;
        self.error = None;
        self.notice = None;
        self.progress = Some(PullProgress {
            phase: "runtime".into(),
            message: format!("Preparing runtime & {}…", spec.display_name),
            downloaded_bytes: 0,
            total_bytes: None,
            speed_bytes_per_sec: 0.0,
        });
        self.cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.cancel.clone();
        let hw_opt = self.hw_ready.then(|| self.hw.clone());
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let hw = hw_opt.unwrap_or_else(LocalHardwareProfile::detect_cached);
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| e.to_string())
                .and_then(|rt| {
                    let tx_prog = tx.clone();
                    let ctx_prog = ctx.clone();
                    rt.block_on(local_llm::ensure_model_running(
                        &spec,
                        &hw,
                        port,
                        &move |prog| {
                            let _ = tx_prog.send(WorkerMsg::PullUpdate(prog));
                            ctx_prog.request_repaint();
                        },
                        Some(cancel),
                    ))
                });
            let _ = tx.send(WorkerMsg::StartFinished(result.map(Box::new)));
            ctx.request_repaint();
        });
    }

    pub fn trigger_stop(&mut self, ctx: &egui::Context) {
        if self.busy_stopping {
            return;
        }
        self.busy_stopping = true;
        self.error = None;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let res = local_llm::stop_managed_server();
            let _ = tx.send(WorkerMsg::StopFinished(res));
            ctx.request_repaint();
        });
    }

    pub fn cancel_pull(&mut self) {
        self.cancel.store(true, Ordering::Release);
        if self.busy_pulling {
            if let Some(prog) = self.progress.as_mut() {
                prog.phase = "cancelling".into();
                prog.message = "Cancelling…".into();
            } else {
                self.progress = Some(PullProgress {
                    phase: "cancelling".into(),
                    message: "Cancelling…".into(),
                    downloaded_bytes: 0,
                    total_bytes: None,
                    speed_bytes_per_sec: 0.0,
                });
            }
            self.notice = Some("Cancelling…".into());
        }
    }

    fn merge_extra_models(&mut self, items: Vec<LocalModelSpec>) -> usize {
        let mut added = 0usize;
        for item in items {
            let duplicate = self.extra_models.iter().any(|e| {
                e.model_id.eq_ignore_ascii_case(&item.model_id)
                    || (!item.hf_repo.trim().is_empty()
                        && !item.hf_file.trim().is_empty()
                        && e.hf_repo.eq_ignore_ascii_case(&item.hf_repo)
                        && e.hf_file.eq_ignore_ascii_case(&item.hf_file))
            });
            if !duplicate {
                self.extra_models.push(item);
                added += 1;
            }
        }
        self.cap_extra_models();
        added
    }

    fn cap_extra_models(&mut self) {
        if self.extra_models.len() <= MAX_EXTRA_MODELS {
            return;
        }
        let running_id = self
            .server_status
            .as_ref()
            .and_then(|s| s.active_model.clone())
            .or_else(|| self.cached_live_state.as_ref().map(|s| s.model_id.clone()));
        let selected_id = self.selected_model_id.clone();
        let last_ids = self.last_search_ids.clone();
        let mut idx = 0usize;
        while self.extra_models.len() > MAX_EXTRA_MODELS && idx < self.extra_models.len() {
            let id = &self.extra_models[idx].model_id;
            let pinned = id == &selected_id
                || running_id.as_deref() == Some(id.as_str())
                || last_ids.contains(id);
            if !pinned {
                self.extra_models.remove(idx);
            } else {
                idx += 1;
            }
        }
        if self.extra_models.len() > MAX_EXTRA_MODELS {
            let excess = self.extra_models.len() - MAX_EXTRA_MODELS;
            self.extra_models.drain(0..excess);
        }
    }

    pub fn poll(&mut self, ctx: &egui::Context) -> bool {
        if !self.hydrate_started {
            self.start_background_hydration(ctx);
        } else if !self.probed_once {
            self.trigger_probe(ctx);
        }
        if self.server_status.is_none() {
            self.detected_engine = None;
        }
        let trending_recv = self.trending_rx.as_ref().map(|rx| rx.try_recv());
        match trending_recv {
            Some(Ok(res)) => {
                self.trending_rx = None;
                self.trending_refreshing = false;
                match res {
                    Ok(found) => {
                        let total = found.len();
                        let added = self.merge_extra_models(found);
                        let (overlay_gguf, _) = local_llm::load_user_overlay_models();
                        let overlay_added = self.merge_extra_models(overlay_gguf);
                        self.rebuild_ranked();
                        let total_added = added + overlay_added;
                        self.trending_status = Some(if total_added > 0 {
                            format!("HF Hub synced · {total} trending GGUF (+{total_added} new)")
                        } else if total > 0 {
                            format!("HF Hub up to date · {total} trending GGUF")
                        } else {
                            "HF Hub synced (curated catalog active)".to_owned()
                        });
                    }
                    Err(err) => {
                        let (overlay_gguf, _) = local_llm::load_user_overlay_models();
                        let _ = self.merge_extra_models(overlay_gguf);
                        self.rebuild_ranked();
                        self.trending_status = Some(compact_hf_refresh_error(&err));
                    }
                }
            }
            Some(Err(mpsc::TryRecvError::Disconnected)) => {
                self.trending_rx = None;
                self.trending_refreshing = false;
            }
            Some(Err(mpsc::TryRecvError::Empty)) | None => {}
        }
        let mut selection_changed = false;
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                WorkerMsg::Hydrated(msg) => {
                    let HydratedMsg {
                        seq,
                        hw,
                        status,
                        engine,
                        live_state,
                    } = *msg;
                    self.hw = hw;
                    self.hw_ready = true;
                    if let Some(live) = live_state.as_ref() {
                        if !self.workspace_cfg_applied && !self.user_edited {
                            self.endpoint_base = live.endpoint_base.clone();
                        }
                        if !live.hf_repo.trim().is_empty()
                            && !live.hf_file.trim().is_empty()
                            && !self.extra_models.iter().any(|e| {
                                e.model_id.eq_ignore_ascii_case(&live.model_id)
                                    || (e.hf_repo.eq_ignore_ascii_case(&live.hf_repo)
                                        && e.hf_file.eq_ignore_ascii_case(&live.hf_file))
                            })
                        {
                            self.extra_models.push(LocalModelSpec::custom_hf(
                                Some(&live.model_id),
                                &live.hf_repo,
                                &live.hf_file,
                                "Currently running managed local model",
                            ));
                        }
                    }
                    self.cached_live_state = live_state.clone();
                    if seq == self.probe_seq {
                        self.server_status = Some(status.clone());
                        self.detected_engine = engine;
                    }
                    self.rebuild_ranked();

                    if !self.user_edited && self.selected_model_id.trim().is_empty() {
                        if status.healthy && !status.managed {
                            if let Some(first) = status
                                .served_models
                                .first()
                                .or(status.active_model.as_ref())
                            {
                                self.selected_model_id = first.clone();
                                self.selected_hf_repo = None;
                                self.selected_hf_file = None;
                                selection_changed = true;
                            }
                        } else if !self.workspace_cfg_applied {
                            let default_pick = live_state
                                .as_ref()
                                .and_then(|s| self.ranked.iter().find(|m| m.spec.model_id == s.model_id))
                                .or_else(|| {
                                    self.ranked.iter().find(|m| {
                                        m.is_suggested_best
                                            && m.estimate.fit.runnable()
                                            && !is_filtered_local_spec(&m.spec)
                                    })
                                })
                                .or_else(|| {
                                    self.ranked.iter().find(|m| {
                                        m.estimate.fit.runnable()
                                            && !is_filtered_local_spec(&m.spec)
                                    })
                                })
                                .or_else(|| self.ranked.iter().find(|m| m.estimate.fit.runnable()))
                                .or_else(|| self.ranked.first())
                                .map(|m| m.spec.clone());
                            if let Some(spec) = default_pick {
                                self.select_model(&spec);
                                selection_changed = true;
                            }
                        }
                    } else if let (Some(repo), cfg_file) =
                        (self.selected_hf_repo.clone(), self.selected_hf_file.clone())
                    {
                        // Reconcile pre-hydration workspace selection with freshly ranked specs.
                        if let Some(spec) = self
                            .ranked
                            .iter()
                            .find(|m| {
                                m.spec.model_id == self.selected_model_id
                                    || (m.spec.hf_repo.eq_ignore_ascii_case(&repo)
                                        && cfg_file
                                            .as_deref()
                                            .is_none_or(|f| m.spec.hf_file == f))
                            })
                            .map(|m| m.spec.clone())
                        {
                            self.select_model(&spec);
                        }
                    }
                }
                WorkerMsg::HardwareRefreshed(hw) => {
                    self.busy_refreshing_hw = false;
                    self.hw = *hw;
                    self.hw_ready = true;
                    self.rebuild_ranked();
                    self.notice = Some(format!(
                        "Hardware profile refreshed ({}).",
                        self.hw.accelerator.short_tag()
                    ));
                }
                WorkerMsg::Probed(msg) => {
                    let ProbedMsg {
                        seq,
                        status,
                        engine,
                        live_state,
                    } = *msg;
                    self.in_flight_probe = false;
                    if seq != self.probe_seq {
                        continue;
                    }
                    self.cached_live_state = live_state;
                    if status.healthy
                        && !status.managed
                        && !self.user_edited
                        && self.selected_model_id.trim().is_empty()
                    {
                        if let Some(first) = status
                            .served_models
                            .first()
                            .or(status.active_model.as_ref())
                        {
                            self.selected_model_id = first.clone();
                            self.selected_hf_repo = None;
                            self.selected_hf_file = None;
                            selection_changed = true;
                        }
                    }
                    self.server_status = Some(status);
                    self.detected_engine = engine;
                    self.rebuild_ranked();
                }
                WorkerMsg::SearchFinished(searched_query, res) => {
                    self.busy_searching = false;
                    match res {
                        Ok(found) => {
                            let count = found.len();
                            self.last_search_query = searched_query;
                            self.last_search_ids =
                                found.iter().map(|s| s.model_id.clone()).collect();
                            let _ = self.merge_extra_models(found);
                            self.rebuild_ranked();
                            self.notice = Some(if count == 0 {
                                "No single-file GGUF models matched that Hugging Face query.".into()
                            } else {
                                format!(
                                    "Added {count} Hugging Face GGUF option(s) ranked for your hardware."
                                )
                            });
                        }
                        Err(e) => self.error = Some(e),
                    }
                }
                WorkerMsg::PullUpdate(prog) => {
                    if !self.cancel.load(Ordering::Acquire) {
                        self.progress = Some(prog);
                    }
                }
                WorkerMsg::StartFinished(res) => {
                    self.busy_pulling = false;
                    match res {
                        Ok(state) => {
                            let state = *state;
                            self.endpoint_base = state.endpoint_base.clone();
                            self.selected_model_id = state.model_id.clone();
                            self.selected_hf_repo =
                                (!state.hf_repo.trim().is_empty()).then(|| state.hf_repo.clone());
                            self.selected_hf_file =
                                (!state.hf_file.trim().is_empty()).then(|| state.hf_file.clone());
                            self.progress = None;
                            self.error = None;
                            self.notice = Some(format!(
                                "Live: {} on :{} ({}, {}K ctx)",
                                state.model_id,
                                state.port,
                                state.accelerator,
                                state.ctx_size / 1024
                            ));
                            // Optimistic healthy status so `is_selected_running()` is immediately
                            // true on the completion frame before the follow-up probe finishes.
                            let optimistic_status = LocalServerStatus {
                                healthy: true,
                                managed: true,
                                endpoint_base: state.endpoint_base.clone(),
                                active_model: Some(state.model_id.clone()),
                                served_models: vec![state.model_id.clone()],
                                state: Some(state.clone()),
                                detail: format!(
                                    "Managed llama-server live on :{}",
                                    state.port
                                ),
                            };
                            self.detected_engine = Some(optimistic_status.detected_engine());
                            self.server_status = Some(optimistic_status);
                            self.cached_live_state = Some(state);
                            self.rebuild_ranked();
                            selection_changed = true;
                            self.trigger_probe(ctx);
                        }
                        Err(e) => {
                            self.progress = None;
                            if self.cancel.load(Ordering::Acquire)
                                && e.to_ascii_lowercase().contains("cancel")
                            {
                                self.notice = Some("Cancelled Local LLM pull / startup.".into());
                                self.error = None;
                            } else {
                                self.error = Some(e);
                            }
                        }
                    }
                }
                WorkerMsg::StopFinished(res) => {
                    self.busy_stopping = false;
                    match res {
                        Ok(true) => {
                            self.cached_live_state = None;
                            self.server_status = None;
                            self.detected_engine = None;
                            self.notice = Some("Stopped managed local LLM server.".into());
                        }
                        Ok(false) => {
                            self.cached_live_state = None;
                            self.notice = Some("No managed local LLM server was running.".into());
                        }
                        Err(e) => self.error = Some(e),
                    }
                    self.trigger_probe(ctx);
                }
            }
        }
        if !self.in_flight_probe && std::mem::take(&mut self.pending_probe) {
            self.trigger_probe(ctx);
        }
        selection_changed
    }

    /// Render the Local LLM setup panel. Returns `true` if `selected_model_id` changed.
    ///
    /// - `max_list_height`: `Some(h)` wraps the model gallery in a bounded `ScrollArea`
    ///   (used in Create Workspace); `None` renders inline with no nested `ScrollArea`
    ///   (used inside the scrollable Settings modal).
    /// - `standalone_cta`: `true` shows the inline `"Pull & Start Local LLM"` row;
    ///   `false` delegates the primary action to the modal's unified pinned footer.
    pub fn show(
        &mut self,
        ui: &mut Ui,
        ctx: &egui::Context,
        editable: bool,
        max_list_height: Option<f32>,
        standalone_cta: bool,
    ) -> bool {
        if !self.trending_started {
            self.trending_started = true;
            self.trigger_trending_refresh(ctx);
        }
        let mut changed = self.poll(ctx);
        let detected_engine = if let Some(st) = self.server_status.as_ref().filter(|st| st.healthy)
        {
            Some(
                *self
                    .detected_engine
                    .get_or_insert_with(|| st.detected_engine()),
            )
        } else {
            None
        };
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;

        let selected_ranked = self
            .ranked
            .iter()
            .find(|m| m.spec.model_id == self.selected_model_id)
            .cloned();
        let baseline_est = selected_ranked
            .as_ref()
            .map(|m| m.estimate.clone())
            .or_else(|| {
                self.ranked
                    .iter()
                    .find(|m| {
                        m.is_suggested_best
                            && m.estimate.fit.runnable()
                            && !is_filtered_local_spec(&m.spec)
                    })
                    .or_else(|| {
                        self.ranked
                            .iter()
                            .find(|m| m.estimate.fit.runnable() && !is_filtered_local_spec(&m.spec))
                    })
                    .or_else(|| self.ranked.iter().find(|m| m.estimate.fit.runnable()))
                    .map(|m| m.estimate.clone())
            });

        // 1. WOW Hardware Instrument Plate + 2-Track VRAM/RAM Readiness Meter + Live Lifecycle Strip
        let accel_tone = if !self.hw_ready {
            p.teal
        } else if self.hw.has_gpu() {
            p.green
        } else {
            p.teal
        };
        let mut do_refresh = false;
        let mut do_stop = false;
        let plate_resp = egui::Frame::new()
            .fill(p.panel)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(9)
            .inner_margin(egui::Margin::symmetric(12, 10))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());

                // Header row: vector accelerator emblem + rig label + right-pinned [Refresh]/[Stop]
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        let managed_healthy = self
                            .server_status
                            .as_ref()
                            .is_some_and(|s| s.managed && s.healthy);
                        if managed_healthy {
                            let stop_lbl = if self.busy_stopping {
                                "Stopping…"
                            } else {
                                "Stop"
                            };
                            if ui
                                .add_enabled_ui(
                                    editable && !self.busy_pulling && !self.busy_stopping,
                                    |ui| theme::tinted_btn(ui, stop_lbl, p.coral),
                                )
                                .inner
                                .on_hover_text("Stop the managed local llama-server process")
                                .clicked()
                            {
                                do_stop = true;
                            }
                        }
                        let refresh_lbl = if self.busy_refreshing_hw {
                            "Refreshing…"
                        } else {
                            "Refresh"
                        };
                        if ui
                            .add_enabled_ui(
                                editable && !self.busy_pulling && !self.busy_refreshing_hw,
                                |ui| theme::ghost_btn(ui, refresh_lbl),
                            )
                            .inner
                            .on_hover_text(
                                "Re-detect local CPU/GPU hardware in the background and re-probe the loopback server.",
                            )
                            .clicked()
                        {
                            do_refresh = true;
                        }
                        if self.busy_refreshing_hw || !self.hw_ready {
                            design::inline_calm_spinner(ui, 13.0_f32, accel_tone);
                        }
                        ui.with_layout(egui::Layout::left_to_right(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0_f32;
                            paint_accelerator_emblem(
                                ui,
                                self.hw.has_gpu(),
                                accel_tone,
                                p,
                                dark,
                            );
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 1.0_f32;
                                let rig_title = if !self.hw_ready {
                                    "Detecting local hardware…".to_owned()
                                } else if self.hw.has_gpu() {
                                    self.hw.recommended_rig_label.clone()
                                } else {
                                    clean_cpu_title(&self.hw.cpu_model)
                                };
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                    ui.add(
                                        egui::Label::new(
                                            design::semibold(&rig_title, 13.0_f32).color(p.text),
                                        )
                                        .truncate(),
                                    );
                                    if self.hw_ready {
                                        design::pill_tag(
                                            ui,
                                            self.hw.accelerator.short_tag(),
                                            accel_tone,
                                            true,
                                            false,
                                        );
                                    }
                                });
                                let subtitle = if self.hw_ready {
                                    let mut parts = Vec::with_capacity(4);
                                    if self.hw.has_gpu() {
                                        parts.push(self.hw.accelerator.label());
                                        parts.push(format!(
                                            "{}c/{}t CPU",
                                            self.hw.physical_cores, self.hw.logical_cores
                                        ));
                                        let bw = self.hw.primary_gpu_bandwidth_gb_s();
                                        if bw > 0.0 {
                                            parts.push(format!("{bw:.0} GB/s VRAM"));
                                        }
                                    } else {
                                        let simd = if self.hw.has_avx512 {
                                            "AVX-512"
                                        } else if self.hw.has_avx2 {
                                            "AVX2"
                                        } else if self.hw.has_neon {
                                            "NEON"
                                        } else {
                                            "scalar"
                                        };
                                        parts.push(format!(
                                            "{}c/{}t · {simd}",
                                            self.hw.physical_cores, self.hw.logical_cores
                                        ));
                                        if self.hw.cpu_bandwidth_gb_s > 0.0 {
                                            parts.push(format!(
                                                "{:.0} GB/s",
                                                self.hw.cpu_bandwidth_gb_s
                                            ));
                                        }
                                    }
                                    if let Some(est) = &baseline_est {
                                        if !est.matched_profile.is_empty()
                                            && !rig_title
                                                .to_ascii_lowercase()
                                                .contains(&est.matched_profile.to_ascii_lowercase())
                                        {
                                            parts.push(format!("Baseline: {}", est.matched_profile));
                                        }
                                    }
                                    parts.join(" · ")
                                } else {
                                    "Scanning CPU cores, system memory, and GPU backends…"
                                        .to_owned()
                                };
                                let sub_resp = ui.add(
                                    egui::Label::new(
                                        RichText::new(subtitle).size(11.0_f32).color(p.muted),
                                    )
                                    .truncate(),
                                );
                                if let Some(est) = &baseline_est {
                                    if !est.matched_profile.is_empty() {
                                        let matched = est.matched_profile.clone();
                                        let source = est.benchmark_source.clone();
                                        sub_resp.on_hover_ui(move |ui| {
                                            let tp = theme::palette(ui);
                                            ui.set_max_width(340.0_f32);
                                            let header = if source.is_empty() {
                                                format!("Throughput baseline: {matched}")
                                            } else {
                                                format!("Throughput baseline: {matched} · {source}")
                                            };
                                            ui.label(
                                                design::semibold(header, 12.0_f32).color(tp.text),
                                            );
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(
                                                        "Token/s predictions come from published community llama-bench measurements for your hardware. Once you run a model, locally measured tok/s replaces the estimate.",
                                                    )
                                                    .size(11.5_f32)
                                                    .color(tp.muted),
                                                )
                                                .wrap(),
                                            );
                                        });
                                    }
                                }
                            });
                        });
                    });
                });

                // 2-Track Truthful Stacked VRAM & System RAM Readiness Meter
                if self.hw_ready {
                    ui.add_space(7.0_f32);
                    paint_memory_readiness_meter(
                        ui,
                        &self.hw,
                        selected_ranked.as_ref(),
                        p,
                        dark,
                    );
                }

                // Bottom Live Server Lifecycle Status Strip
                ui.add_space(6.0_f32);
                design::divider_h(ui);
                ui.add_space(5.0_f32);
                paint_server_lifecycle_strip(
                    ui,
                    self.server_status.as_ref(),
                    detected_engine,
                    &self.endpoint_base,
                    p,
                    dark,
                );
            })
            .response;
        design::specimen_card_chrome(
            ui.painter(),
            plate_resp.rect,
            9.0_f32,
            Some(accel_tone),
            p,
            dark,
        );
        if do_refresh {
            self.trigger_hw_refresh(ctx);
            ui.ctx().request_repaint();
        }
        if do_stop {
            self.trigger_stop(ctx);
            ui.ctx().request_repaint();
        }

        // 1b. Unexposed Host GPU / CPU Fallback Banner (compact, zero repeated GPU names)
        if self.hw_ready
            && (self.hw.gpu_access_hint.is_some() || !self.hw.unexposed_host_gpus.is_empty())
        {
            ui.add_space(5.0_f32);
            let banner_fill = p.wash(p.amber);
            let amber_ink = p.ink_on(p.amber, banner_fill);
            let note_resp = egui::Frame::new()
                .fill(banner_fill)
                .stroke(Stroke::new(1.0_f32, p.border_for(p.amber)))
                .corner_radius(7)
                .inner_margin(egui::Margin {
                    left: 13,
                    right: 10,
                    top: 6,
                    bottom: 6,
                })
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    let tag = if !self.hw.unexposed_host_gpus.is_empty() {
                        "HOST GPU NOT EXPOSED"
                    } else {
                        "CPU FALLBACK"
                    };
                    if let Some(hint) = &self.hw.gpu_access_hint {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0, 2.0);
                            ui.label(design::mono_bold(tag, 10.5_f32).color(amber_ink));
                            ui.add(
                                egui::Label::new(
                                    RichText::new(hint).size(11.0_f32).color(p.text),
                                )
                                .wrap(),
                            );
                        });
                    } else if !self.hw.unexposed_host_gpus.is_empty() {
                        let names = self
                            .hw
                            .unexposed_host_gpus
                            .iter()
                            .map(|g| {
                                if g.vram_gb > 0.0 {
                                    format!("{} ({:.0} GB)", g.name, g.vram_gb)
                                } else {
                                    g.name.clone()
                                }
                            })
                            .collect::<Vec<_>>()
                            .join(", ");
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0, 2.0);
                            ui.label(design::mono_bold(tag, 10.5_f32).color(amber_ink));
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!("· {names} — running in CPU mode"))
                                        .size(11.0_f32)
                                        .color(p.text),
                                )
                                .wrap(),
                            );
                        });
                    }
                })
                .response;
            let nr = note_resp.rect;
            if nr.height() > 14.0_f32 {
                let spine = Rect::from_min_max(
                    Pos2::new(nr.left() + 2.0_f32, nr.top() + 5.0_f32),
                    Pos2::new(nr.left() + 4.5_f32, nr.bottom() - 5.0_f32),
                );
                ui.painter().rect_filled(spine, 1.5_f32, amber_ink);
            }
        }

        // 1c. Live External Loopback Server Picker (Ollama / LM Studio / vLLM / SGLang)
        let external_live = self
            .server_status
            .as_ref()
            .filter(|st| st.healthy && !st.managed)
            .cloned();
        if let Some(ext) = external_live {
            ui.add_space(6.0_f32);
            let ext_fill = p.wash(p.teal);
            let teal_ink = p.ink_on(p.teal, ext_fill);
            let ext_engine_name = detected_engine
                .unwrap_or_else(|| ext.detected_engine())
                .display_name();
            let ext_resp = egui::Frame::new()
                .fill(ext_fill)
                .stroke(Stroke::new(1.0_f32, p.border_for(p.teal)))
                .corner_radius(7)
                .inner_margin(egui::Margin {
                    left: 13,
                    right: 10,
                    top: 8,
                    bottom: 8,
                })
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                        ui.label(
                            design::mono_bold(
                                format!("Connected · {ext_engine_name}"),
                                11.0_f32,
                            )
                            .color(teal_ink),
                        );
                        ui.label(RichText::new("·").size(11.0_f32).color(p.muted));
                        ui.label(design::mono_bold(&ext.endpoint_base, 11.5_f32).color(p.text));
                        if !ext.served_models.is_empty() {
                            let count_lbl = if ext.served_models.len() == 1 {
                                "1 served model".to_owned()
                            } else {
                                format!("{} served models", ext.served_models.len())
                            };
                            ui.label(RichText::new(count_lbl).size(11.0_f32).color(p.muted));
                        }
                    });
                    if !ext.served_models.is_empty() {
                        ui.add_space(4.0_f32);
                        ui.label(
                            RichText::new("Served models (click to select):")
                                .size(11.0_f32)
                                .color(p.muted),
                        );
                        ui.add_space(3.0_f32);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
                            for served_id in &ext.served_models {
                                let active = self.selected_model_id == *served_id
                                    && self.selected_hf_repo.is_none();
                                if toggle_chip(ui, served_id, active, editable, p.teal, p)
                                    .on_hover_text(format!(
                                        "Use served model '{served_id}' on {}",
                                        ext.endpoint_base
                                    ))
                                    .clicked()
                                {
                                    self.select_external_model_from_user(served_id.clone());
                                    changed = true;
                                    ui.ctx().request_repaint();
                                }
                            }
                        });
                    }
                    ui.add_space(5.0_f32);
                    let mut custom_id = if self.selected_hf_repo.is_none() {
                        self.selected_model_id.clone()
                    } else {
                        String::new()
                    };
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        ui.label(
                            RichText::new("Custom model ID:")
                                .size(11.0_f32)
                                .color(p.muted),
                        );
                        if ui
                            .add_enabled(
                                editable,
                                egui::TextEdit::singleline(&mut custom_id)
                                    .font(egui::FontId::proportional(13.0_f32))
                                    .hint_text("e.g. qwen3:8b or llama3.2:latest")
                                    .desired_width(ui.available_width().max(100.0_f32)),
                            )
                            .changed()
                        {
                            self.select_external_model_from_user(custom_id);
                            changed = true;
                        }
                    });
                })
                .response;
            let er = ext_resp.rect;
            if er.height() > 14.0_f32 {
                let spine = Rect::from_min_max(
                    Pos2::new(er.left() + 2.0_f32, er.top() + 6.0_f32),
                    Pos2::new(er.left() + 4.5_f32, er.bottom() - 6.0_f32),
                );
                ui.painter().rect_filled(spine, 1.5_f32, teal_ink);
            }
        }

        let endpoint_ok =
            local_llm::normalize_loopback_endpoint_base(&self.endpoint_base).is_ok();

        // 1d. Compact SUGGESTED BEST quick-jump card — hidden whenever the best model is ALREADY selected.
        if self.hw_ready {
            if let Some(best) = self
                .ranked
                .iter()
                .find(|m| {
                    m.is_suggested_best
                        && m.estimate.fit.runnable()
                        && !is_filtered_local_spec(&m.spec)
                        && m.spec.model_id != self.selected_model_id
                })
                .cloned()
            {
                ui.add_space(6.0_f32);
                let mut use_and_start_best = false;
                let mut select_best_only = false;
                let best_running = self.server_status.as_ref().is_some_and(|st| {
                    st.healthy && st.active_model.as_deref() == Some(best.spec.model_id.as_str())
                });
                let best_resp = egui::Frame::new()
                    .fill(p.wash(p.green))
                    .stroke(Stroke::new(1.0_f32, p.border_for(p.green)))
                    .corner_radius(8)
                    .inner_margin(egui::Margin::symmetric(11, 7))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                if best_running {
                                    design::pill_tag(ui, "LIVE NOW", p.green, true, true);
                                } else if standalone_cta && !self.is_non_managed_endpoint() {
                                    if ui
                                        .add_enabled_ui(
                                            editable && !self.busy_pulling && endpoint_ok,
                                            |ui| theme::tinted_btn(ui, "Use & Start", p.green),
                                        )
                                        .inner
                                        .on_hover_ui(|ui| {
                                            let tp = theme::palette(ui);
                                            ui.set_max_width(300.0_f32);
                                            ui.add(
                                                egui::Label::new(
                                                    RichText::new(
                                                        "Select this recommended model and immediately pull & start llama-server.",
                                                    )
                                                    .size(12.0_f32)
                                                    .color(tp.text),
                                                )
                                                .wrap(),
                                            );
                                        })
                                        .clicked()
                                    {
                                        use_and_start_best = true;
                                    }
                                } else if ui
                                    .add_enabled_ui(editable, |ui| {
                                        theme::tinted_btn(ui, "Select best", p.green)
                                    })
                                    .inner
                                    .clicked()
                                {
                                    select_best_only = true;
                                }
                                ui.with_layout(egui::Layout::left_to_right(Align::Center), |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                    design::pill_tag(ui, "SUGGESTED BEST", p.green, true, false);
                                    ui.add(
                                        egui::Label::new(
                                            design::semibold(&best.spec.display_name, 13.0_f32)
                                                .color(p.text),
                                        )
                                        .truncate(),
                                    );
                                });
                            });
                        });
                        ui.add_space(2.0_f32);
                        let tok_text = if let Some(m) = best.measured_decode_tok_s {
                            format!("{m:.1} tok/s (measured)")
                        } else {
                            format!("~{:.1} tok/s", best.estimate.estimated_decode_tok_s)
                        };
                        let mem_unit = match best.estimate.fit {
                            ExecutionFit::GpuOptimal => "VRAM",
                            ExecutionFit::GpuPartial => "VRAM+RAM",
                            ExecutionFit::CpuOptimal | ExecutionFit::CpuTight => "RAM",
                            ExecutionFit::TooLarge => {
                                if self.hw.has_gpu() {
                                    "VRAM/RAM"
                                } else {
                                    "RAM"
                                }
                            }
                        };
                        let meta = format!(
                            "{tok_text} · {:.1} GB dl · {:.1} GB {mem_unit} · {} · {}K ctx",
                            best.spec.size_gb(),
                            best.estimate.required_memory_gb,
                            best.estimate.fit.label(),
                            best.estimate.recommended_ctx_size / 1024
                        );
                        ui.add(
                            egui::Label::new(RichText::new(meta).size(11.0_f32).color(p.muted))
                                .wrap(),
                        )
                        .on_hover_ui(|ui| show_benchmark_tooltip(ui, &best, true));
                    })
                    .response;
                design::specimen_card_chrome(
                    ui.painter(),
                    best_resp.rect,
                    8.0_f32,
                    Some(p.green),
                    p,
                    dark,
                );
                if use_and_start_best {
                    self.select_model_from_user(&best.spec);
                    changed = true;
                    self.trigger_pull_and_start(ctx);
                    ui.ctx().request_repaint();
                } else if select_best_only {
                    self.select_model_from_user(&best.spec);
                    changed = true;
                    ui.ctx().request_repaint();
                }
            }
        }

        // 2. Hugging Face Search Row (`design::search_field`) + Refresh HF + Segmented Sort Bar
        ui.add_space(7.0_f32);
        let mut do_search = false;
        let mut do_trending_refresh = false;
        let has_query = !self.search_query.trim().is_empty();
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                let refresh_hf_lbl = if self.trending_refreshing {
                    "Syncing…"
                } else {
                    "Refresh HF"
                };
                if ui
                    .add_enabled_ui(editable && !self.trending_refreshing, |ui| {
                        theme::ghost_btn(ui, refresh_hf_lbl)
                    })
                    .inner
                    .on_hover_text(
                        "Fetch latest trending GGUF releases from Hugging Face Hub and reload ~/.config/ai-personas/models.json.",
                    )
                    .clicked()
                {
                    do_trending_refresh = true;
                }
                if self.trending_refreshing {
                    design::inline_calm_spinner(ui, 12.0_f32, p.teal);
                }
                let search_lbl = if self.busy_searching {
                    "Searching…"
                } else {
                    "Search HF Hub"
                };
                if ui
                    .add_enabled_ui(editable && !self.busy_searching && has_query, |ui| {
                        theme::tinted_btn(ui, search_lbl, p.teal)
                    })
                    .inner
                    .clicked()
                {
                    do_search = true;
                }
                if self.busy_searching {
                    design::inline_calm_spinner(ui, 13.0_f32, p.accent);
                }
                let avail_w = ui.available_width().max(80.0_f32);
                ui.allocate_ui_with_layout(
                    egui::vec2(avail_w, ui.spacing().interact_size.y),
                    egui::Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.set_width(avail_w);
                        ui.add_enabled_ui(editable && !self.busy_searching, |ui| {
                            let edit_id = ui
                                .id()
                                .with(("studio-search-field", "local-llm-hf-search"));
                            let had_focus = ui.memory(|m| m.has_focus(edit_id));
                            if design::search_field(
                                ui,
                                &mut self.search_query,
                                "Filter gallery or paste HF owner/repo / URL…",
                                "local-llm-hf-search",
                            ) {
                                let trimmed = self.search_query.trim();
                                if trimmed.is_empty() {
                                    self.last_search_query.clear();
                                    self.last_search_ids.clear();
                                } else if trimmed != self.last_search_query {
                                    self.last_search_ids.clear();
                                }
                            }
                            if had_focus
                                && !ui.memory(|m| m.has_focus(edit_id))
                                && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                && !self.search_query.trim().is_empty()
                            {
                                do_search = true;
                            }
                        });
                    },
                );
            });
        });
        if do_search {
            self.trigger_hf_search(ctx);
            ui.ctx().request_repaint();
        }
        if do_trending_refresh {
            self.trigger_trending_refresh(ctx);
            ui.ctx().request_repaint();
        }

        ui.add_space(3.0_f32);
        ui.add(
            egui::Label::new(
                RichText::new(
                    "Tip: paste any Hugging Face owner/repo or URL to inspect live, or add custom models via ~/.config/ai-personas/models.json.",
                )
                .size(10.5_f32)
                .color(p.muted),
            )
            .wrap(),
        );
        if self.trending_refreshing {
            ui.add(
                egui::Label::new(
                    RichText::new("Syncing trending GGUF releases from Hugging Face Hub…")
                        .size(10.5_f32)
                        .color(p.ink(p.teal)),
                )
                .truncate(),
            );
        } else if let Some(status) = &self.trending_status {
            let status_color = if status.starts_with("HF Hub synced")
                || status.starts_with("HF Hub up to date")
            {
                p.ink(p.teal)
            } else {
                p.muted
            };
            ui.add(
                egui::Label::new(RichText::new(status).size(10.5_f32).color(status_color))
                    .truncate(),
            )
            .on_hover_text(status);
        }

        ui.add_space(5.0_f32);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(8.0, 4.0);
            if design::segmented_tabs(
                ui,
                "local-llm-sort-tabs",
                &mut self.sort_mode,
                &[
                    (SortMode::Recommended, "Recommended", None),
                    (SortMode::FastestTokS, "Fastest", None),
                    (SortMode::HighestQuality, "Quality", None),
                    (SortMode::Smallest, "Smallest", None),
                ],
                None,
            ) {
                ui.ctx().request_repaint();
            }
            if toggle_chip_sized(
                ui,
                if self.runnable_only {
                    "✓ Runnable only"
                } else {
                    "Runnable only"
                },
                self.runnable_only,
                editable,
                p.green,
                p,
                12.5_f32,
                32.0_f32,
                7,
            )
            .on_hover_ui(|ui| {
                let tp = theme::palette(ui);
                ui.set_max_width(280.0_f32);
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Hide models that exceed your detected VRAM / RAM envelope",
                        )
                        .size(12.0_f32)
                        .color(tp.text),
                    )
                    .wrap(),
                );
            })
            .clicked()
            {
                self.runnable_only = !self.runnable_only;
                ui.ctx().request_repaint();
            }
        });

        // 4. Hardware-Ranked Hugging Face Model Specimen Gallery
        ui.add_space(6.0_f32);
        let tokens = search_tokens(&self.search_query);
        let match_live_search_ids = !self.last_search_ids.is_empty()
            && self.search_query.trim() == self.last_search_query;
        let mut indices: Vec<usize> = self
            .ranked
            .iter()
            .enumerate()
            .filter(|(_, m)| !self.runnable_only || local_model_is_runnable(m, &self.hw))
            .filter(|(_, m)| {
                tokens.is_empty()
                    || (match_live_search_ids && self.last_search_ids.contains(&m.spec.model_id))
                    || model_matches_tokens(&m.spec, &tokens)
            })
            .map(|(i, _)| i)
            .collect();
        match self.sort_mode {
            SortMode::Recommended => {}
            SortMode::FastestTokS => {
                indices.sort_by(|&a, &b| {
                    self.ranked[b]
                        .estimate
                        .fit
                        .runnable()
                        .cmp(&self.ranked[a].estimate.fit.runnable())
                        .then_with(|| {
                            self.ranked[b]
                                .effective_tok_s()
                                .partial_cmp(&self.ranked[a].effective_tok_s())
                                .unwrap_or(std::cmp::Ordering::Equal)
                        })
                });
            }
            SortMode::HighestQuality => {
                indices.sort_by(|&a, &b| {
                    self.ranked[b]
                        .estimate
                        .fit
                        .runnable()
                        .cmp(&self.ranked[a].estimate.fit.runnable())
                        .then_with(|| {
                            self.ranked[b]
                                .spec
                                .quality_tier
                                .cmp(&self.ranked[a].spec.quality_tier)
                        })
                        .then_with(|| {
                            self.ranked[b]
                                .spec
                                .total_params_b
                                .partial_cmp(&self.ranked[a].spec.total_params_b)
                                .unwrap_or(std::cmp::Ordering::Equal)
                        })
                });
            }
            SortMode::Smallest => {
                indices.sort_by(|&a, &b| {
                    self.ranked[a]
                        .spec
                        .size_bytes
                        .cmp(&self.ranked[b].spec.size_bytes)
                });
            }
        }

        let mut picked_spec: Option<LocalModelSpec> = None;
        let hw_ref = &self.hw;
        let visible_cap = if max_list_height.is_some() { 6usize } else { 8usize };
        let filtering_by_search = !tokens.is_empty();
        let total_models = indices.len();
        let show_expand_toggle = !filtering_by_search && total_models > visible_cap;
        let mut visible_indices: Vec<usize> = if show_expand_toggle && !self.show_all_models {
            let mut slice = indices[..visible_cap].to_vec();
            if let Some(&sel_idx) = indices[visible_cap..]
                .iter()
                .find(|&&i| self.ranked[i].spec.model_id == self.selected_model_id)
            {
                slice.push(sel_idx);
            }
            slice
        } else {
            indices
        };
        let mut toggle_expand_models = false;

        if !self.hw_ready {
            design::state_card(
                ui,
                design::StateKind::Loading,
                "Ranking Hugging Face GGUF models for your hardware…",
                "Inspecting CPU, RAM, and GPU memory bandwidth in the background.",
                |_| {},
            );
        } else if visible_indices.is_empty() {
            design::state_card(
                ui,
                design::StateKind::Empty,
                "No matching GGUF models in gallery",
                "Click 'Search HF Hub' above to inspect any Hugging Face GGUF repository live.",
                |_| {},
            );
        } else {
            egui::Frame::new()
                .fill(p.field)
                .stroke(Stroke::new(1.0_f32, p.border))
                .corner_radius(8)
                .inner_margin(egui::Margin::same(4))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 0.0_f32;
                    for (row_idx, idx) in visible_indices.drain(..).enumerate() {
                        if row_idx > 0 {
                            ui.add_space(4.0_f32);
                        }
                        let m = &self.ranked[idx];
                        let selected = self.selected_model_id == m.spec.model_id;
                        if paint_model_specimen_row(ui, m, selected, editable, hw_ref, p, dark) {
                            picked_spec = Some(m.spec.clone());
                        }
                    }
                    if show_expand_toggle {
                        ui.add_space(6.0_f32);
                        ui.horizontal(|ui| {
                            let lbl = if self.show_all_models {
                                "Show fewer ▴".to_owned()
                            } else {
                                format!("Show all {total_models} models ▾")
                            };
                            if theme::ghost_btn(ui, &lbl).clicked() {
                                toggle_expand_models = true;
                            }
                        });
                    }
                });
        }
        if toggle_expand_models {
            self.show_all_models = !self.show_all_models;
            ui.ctx().request_repaint();
        }
        if let Some(spec) = picked_spec {
            self.select_model_from_user(&spec);
            changed = true;
            ui.ctx().request_repaint();
        }

        // 5. TooLarge Advisory Banner (semantic coral wash + left spine)
        let selected_too_large_note = self
            .ranked
            .iter()
            .find(|m| m.spec.model_id == self.selected_model_id)
            .filter(|m| !local_model_is_runnable(m, &self.hw))
            .map(|m| {
                let req = m.estimate.required_memory_gb.max(m.spec.size_gb());
                if m.estimate.fit.runnable()
                    && self.hw.ram_available_gb.is_finite()
                    && self.hw.ram_available_gb > 0.0
                {
                    format!(
                        "{} (requires ~{req:.1} GB, but only {:.1} GB free RAM is currently available)",
                        m.estimate.fit_note, self.hw.ram_available_gb
                    )
                } else {
                    m.estimate.fit_note.clone()
                }
            });
        if let Some(note) = &selected_too_large_note {
            ui.add_space(6.0_f32);
            let best_fit_spec = self
                .ranked
                .iter()
                .find(|m| {
                    m.is_suggested_best
                        && local_model_is_runnable(m, &self.hw)
                        && !is_filtered_local_spec(&m.spec)
                })
                .or_else(|| {
                    self.ranked.iter().find(|m| {
                        local_model_is_runnable(m, &self.hw) && !is_filtered_local_spec(&m.spec)
                    })
                })
                .or_else(|| self.ranked.iter().find(|m| local_model_is_runnable(m, &self.hw)))
                .map(|m| m.spec.clone());
            let mut pick_best_fit = false;
            let warn_fill = p.wash(p.coral);
            let coral_ink = p.ink_on(p.coral, warn_fill);
            let warn_resp = egui::Frame::new()
                .fill(warn_fill)
                .stroke(Stroke::new(1.0_f32, p.border_for(p.coral)))
                .corner_radius(7)
                .inner_margin(egui::Margin {
                    left: 13,
                    right: 10,
                    top: 7,
                    bottom: 7,
                })
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                        ui.label(design::mono_bold("EXCEEDS MEMORY", 11.0_f32).color(coral_ink));
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!(
                                    "· {note}. Loading this model may fail or swap heavily."
                                ))
                                .size(11.5_f32)
                                .color(p.text),
                            )
                            .wrap(),
                        );
                        if let Some(best) = &best_fit_spec {
                            let btn_lbl = format!("Pick Best Fit ({})", best.display_name);
                            if ui
                                .add_enabled_ui(editable, |ui| {
                                    theme::tinted_btn(ui, &btn_lbl, p.teal)
                                })
                                .inner
                                .clicked()
                            {
                                pick_best_fit = true;
                            }
                        }
                    });
                })
                .response;
            let wr = warn_resp.rect;
            if wr.height() > 14.0_f32 {
                let spine = Rect::from_min_max(
                    Pos2::new(wr.left() + 2.0_f32, wr.top() + 5.0_f32),
                    Pos2::new(wr.left() + 4.5_f32, wr.bottom() - 5.0_f32),
                );
                ui.painter().rect_filled(spine, 1.5_f32, coral_ink);
            }
            if pick_best_fit {
                if let Some(best) = best_fit_spec {
                    self.select_model_from_user(&best);
                    changed = true;
                    ui.ctx().request_repaint();
                }
            }
        }

        // 5b. Standalone Pull & Start Action Row (Create Workspace only; Settings uses modal footer)
        if standalone_cta {
            ui.add_space(7.0_f32);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(8.0, 4.0);
                let already_running = self.is_selected_running();
                let has_hf_spec = self.selected_spec().is_some();
                let btn_label = if self.busy_pulling {
                    if self.cancel.load(Ordering::Acquire) {
                        "Cancelling…"
                    } else {
                        "Pulling & starting…"
                    }
                } else if already_running {
                    "Running selected model ✓"
                } else {
                    "Pull & Start Local LLM"
                };
                let pull_enabled = editable
                    && !self.busy_pulling
                    && !self.selected_model_id.trim().is_empty()
                    && !already_running
                    && has_hf_spec
                    && endpoint_ok;
                let hover_hint = if !endpoint_ok {
                    "Enter a valid loopback URL (127.0.0.1 or localhost) first."
                } else if !has_hf_spec {
                    "External loopback model selected — managed Pull & Start applies to Hugging Face GGUF models."
                } else {
                    "Automatically installs llama-server (GPU if available, else CPU), pulls the selected GGUF from Hugging Face, and starts serving on loopback."
                };
                let btn_resp = ui
                    .add_enabled_ui(pull_enabled, |ui| {
                        theme::tinted_btn(ui, btn_label, p.accent)
                    })
                    .inner
                    .on_hover_text(hover_hint)
                    .on_disabled_hover_text(hover_hint);
                if btn_resp.clicked() {
                    self.trigger_pull_and_start(ctx);
                    ui.ctx().request_repaint();
                }
                let selected_display = if self.selected_model_id.trim().is_empty() {
                    "(none)".to_owned()
                } else {
                    self.selected_model_id.clone()
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("Selected: {selected_display}"))
                            .monospace()
                            .size(11.0_f32)
                            .color(p.muted),
                    )
                    .wrap(),
                );
            });
        }

        // 5c. WOW 4-Stage Live Download & Startup Stepper Card
        if let Some(mut prog) = self.progress.clone() {
            prog.message = scrub_secrets(&prog.message);
            ui.add_space(7.0_f32);
            let cancelling = self.cancel.load(Ordering::Acquire);
            if paint_download_progress_card(ui, &prog, cancelling, p, dark) {
                self.cancel_pull();
                ui.ctx().request_repaint();
            }
        }

        // 5d. Status Notice Banner (subtle teal semantic wash)
        if let Some(notice) = &self.notice {
            let notice = scrub_secrets(notice);
            ui.add_space(6.0_f32);
            let notice_fill = p.wash(p.teal);
            let notice_ink = p.ink_on(p.teal, notice_fill);
            egui::Frame::new()
                .fill(notice_fill)
                .stroke(Stroke::new(0.85_f32, p.border_for(p.teal)))
                .corner_radius(6)
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.add(
                        egui::Label::new(
                            RichText::new(notice).size(11.5_f32).color(notice_ink),
                        )
                        .wrap(),
                    );
                });
        }

        // 5e. WOW Structured Error Recovery Card
        if let Some(raw_err) = self.error.clone() {
            let err = scrub_secrets(&raw_err);
            ui.add_space(7.0_f32);
            let (diag_title, diag_hint) = diagnose_local_llm_error(&err);
            let detail_text = if diag_hint.is_empty() {
                err.clone()
            } else {
                format!("{diag_hint}\n{err}")
            };
            let mut retry_clicked = false;
            let mut reprobe_clicked = false;
            let mut dismiss_clicked = false;
            let can_retry = editable
                && !self.busy_pulling
                && endpoint_ok
                && self.selected_spec().is_some();
            design::state_card(
                ui,
                design::StateKind::Error,
                diag_title,
                &detail_text,
                |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                    if ui
                        .add_enabled_ui(can_retry, |ui| {
                            theme::tinted_btn(ui, "Retry", p.coral)
                        })
                        .inner
                        .clicked()
                    {
                        retry_clicked = true;
                    }
                    if ui
                        .add_enabled_ui(editable && !self.busy_pulling, |ui| {
                            theme::ghost_btn(ui, "Re-probe server")
                        })
                        .inner
                        .clicked()
                    {
                        reprobe_clicked = true;
                    }
                    if theme::ghost_btn(ui, "Copy").clicked() {
                        ui.ctx().copy_text(err.clone());
                    }
                    if theme::ghost_btn(ui, "Dismiss").clicked() {
                        dismiss_clicked = true;
                    }
                },
            );
            if retry_clicked {
                self.trigger_pull_and_start(ctx);
                ui.ctx().request_repaint();
            } else if reprobe_clicked {
                self.error = None;
                self.trigger_probe(ctx);
                ui.ctx().request_repaint();
            } else if dismiss_clicked {
                self.error = None;
                ui.ctx().request_repaint();
            }
        }

        // 6. Advanced Local Endpoint Override (custom port / Ollama / LM Studio / vLLM / SGLang)
        ui.add_space(7.0_f32);
        ui.collapsing(
            "Advanced local endpoint (custom port / Ollama / LM Studio / vLLM / SGLang)",
            |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(5.0, 4.0);
                    ui.label(RichText::new("Presets:").size(11.0_f32).color(p.muted));
                    for (label, url) in [
                        ("Managed (:18080)", "http://127.0.0.1:18080/v1"),
                        ("Ollama (:11434)", "http://127.0.0.1:11434/v1"),
                        ("LM Studio (:1234)", "http://127.0.0.1:1234/v1"),
                        ("vLLM (:8000)", "http://127.0.0.1:8000/v1"),
                        ("SGLang (:30000)", "http://127.0.0.1:30000/v1"),
                    ] {
                        let active = self.endpoint_base.trim().eq_ignore_ascii_case(url);
                        if toggle_chip(
                            ui,
                            label,
                            active,
                            editable && !self.busy_pulling,
                            p.teal,
                            p,
                        )
                        .clicked()
                        {
                            self.endpoint_base = url.to_owned();
                            self.on_endpoint_edited();
                            self.trigger_probe(ctx);
                            changed = true;
                            ui.ctx().request_repaint();
                        }
                    }
                });

                ui.add_space(5.0_f32);
                let mut do_probe = false;
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        if ui
                            .add_enabled_ui(editable && !self.busy_pulling, |ui| {
                                theme::ghost_btn(ui, "Probe")
                            })
                            .inner
                            .clicked()
                        {
                            do_probe = true;
                        }
                        ui.with_layout(egui::Layout::left_to_right(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0_f32;
                            ui.label(
                                RichText::new("Loopback URL")
                                    .size(11.5_f32)
                                    .color(p.muted),
                            );
                            let url_resp = ui.add_enabled(
                                editable && !self.busy_pulling,
                                egui::TextEdit::singleline(&mut self.endpoint_base)
                                    .font(egui::FontId::proportional(13.0_f32))
                                    .hint_text("http://127.0.0.1:18080/v1")
                                    .desired_width(ui.available_width().max(100.0_f32)),
                            );
                            if url_resp.changed() {
                                self.on_endpoint_edited();
                                changed = true;
                            }
                            if url_resp.lost_focus()
                                && ui.input(|i| i.key_pressed(egui::Key::Enter))
                            {
                                do_probe = true;
                            }
                        });
                    });
                });
                if do_probe {
                    self.trigger_probe(ctx);
                    ui.ctx().request_repaint();
                }

                if let Err(err) =
                    local_llm::normalize_loopback_endpoint_base(&self.endpoint_base)
                {
                    ui.add_space(3.0_f32);
                    ui.add(
                        egui::Label::new(
                            RichText::new(err).size(11.0_f32).color(p.ink(p.coral)),
                        )
                        .wrap(),
                    );
                }

                let ext_card_visible = self
                    .server_status
                    .as_ref()
                    .is_some_and(|st| st.healthy && !st.managed);
                if !ext_card_visible && self.is_non_managed_endpoint() {
                    ui.add_space(5.0_f32);
                    let mut ext_model = if self.selected_hf_repo.is_none() {
                        self.selected_model_id.clone()
                    } else {
                        String::new()
                    };
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        ui.label(
                            RichText::new("External model ID")
                                .size(11.5_f32)
                                .color(p.muted),
                        );
                        if ui
                            .add_enabled(
                                editable,
                                egui::TextEdit::singleline(&mut ext_model)
                                    .font(egui::FontId::proportional(13.0_f32))
                                    .hint_text("e.g. qwen3:8b or llama3.2:latest")
                                    .desired_width(ui.available_width().max(100.0_f32)),
                            )
                            .changed()
                        {
                            self.select_external_model_from_user(ext_model);
                            changed = true;
                        }
                    });
                }

                ui.add_space(3.0_f32);
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Must remain on loopback (127.0.0.1 or localhost). Existing llama-server, Ollama, LM Studio, vLLM, or SGLang endpoints on localhost also work here.",
                        )
                        .size(11.0_f32)
                        .color(p.muted),
                    )
                    .wrap(),
                );
            },
        );

        if changed {
            ui.ctx().request_repaint();
        }
        changed
    }
}

/// Vector accelerator emblem: silicon GPU die with pins for GPU rigs, precision core grid for CPU.
fn paint_accelerator_emblem(
    ui: &mut Ui,
    is_gpu: bool,
    tone: Color32,
    p: theme::Palette,
    dark: bool,
) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(30.0_f32), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter();
    let well = p.wash(tone);
    let ink = p.ink_on(tone, well);
    painter.rect(
        rect,
        7.0_f32,
        well,
        Stroke::new(1.0_f32, p.border_for(tone)),
        egui::StrokeKind::Inside,
    );
    let c = rect.center();
    if is_gpu {
        // Stylized silicon GPU die + corner pins + compute core diamond
        let die = Rect::from_center_size(c, Vec2::splat(13.0_f32));
        painter.rect(
            die,
            2.5_f32,
            ink.gamma_multiply(if dark { 0.20_f32 } else { 0.14_f32 }),
            Stroke::new(1.25_f32, ink),
            egui::StrokeKind::Inside,
        );
        let pin = Stroke::new(1.1_f32, ink.gamma_multiply(0.85_f32));
        for offset in [-3.5_f32, 0.0_f32, 3.5_f32] {
            painter.line_segment(
                [Pos2::new(c.x + offset, die.top() - 3.0_f32), Pos2::new(c.x + offset, die.top())],
                pin,
            );
            painter.line_segment(
                [Pos2::new(c.x + offset, die.bottom()), Pos2::new(c.x + offset, die.bottom() + 3.0_f32)],
                pin,
            );
            painter.line_segment(
                [Pos2::new(die.left() - 3.0_f32, c.y + offset), Pos2::new(die.left(), c.y + offset)],
                pin,
            );
            painter.line_segment(
                [Pos2::new(die.right(), c.y + offset), Pos2::new(die.right() + 3.0_f32, c.y + offset)],
                pin,
            );
        }
        let d = 3.0_f32;
        painter.add(egui::Shape::convex_polygon(
            vec![
                Pos2::new(c.x, c.y - d),
                Pos2::new(c.x + d, c.y),
                Pos2::new(c.x, c.y + d),
                Pos2::new(c.x - d, c.y),
            ],
            ink,
            Stroke::NONE,
        ));
    } else {
        // Clean 2×2 multi-core CPU grid
        let cell = 4.5_f32;
        let step = 3.2_f32;
        for dx in [-step, step] {
            for dy in [-step, step] {
                let r = Rect::from_center_size(Pos2::new(c.x + dx, c.y + dy), Vec2::splat(cell));
                painter.rect(
                    r,
                    1.2_f32,
                    ink.gamma_multiply(if dark { 0.22_f32 } else { 0.16_f32 }),
                    Stroke::new(1.1_f32, ink),
                    egui::StrokeKind::Inside,
                );
            }
        }
    }
}

fn clean_cpu_title(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "Local CPU".to_owned();
    }
    let cleaned = trimmed
        .replace("(R)", "")
        .replace("(TM)", "")
        .replace("CPU ", "")
        .replace("Processor", "");
    let base = cleaned.split('@').next().unwrap_or(&cleaned);
    let compact = base.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.is_empty() {
        trimmed.to_owned()
    } else {
        compact
    }
}

/// 2-track truthful VRAM & stacked System RAM Readiness Meter (`OS used | Model RAM | Headroom`).
fn paint_memory_readiness_meter(
    ui: &mut Ui,
    hw: &LocalHardwareProfile,
    selected: Option<&RankedLocalModel>,
    p: theme::Palette,
    dark: bool,
) {
    let req_gb = selected.map(|m| m.estimate.required_memory_gb).unwrap_or(0.0);
    let gpu_pct = selected.map(|m| m.estimate.gpu_offload_pct).unwrap_or(0);
    let fit = selected.map(|m| m.estimate.fit);

    let paint_vram_track = |ui: &mut Ui,
                            used_gb: f64,
                            cap_gb: f64,
                            right_note: &str,
                            tone: Color32| {
        let ratio = if cap_gb > 0.05 {
            (used_gb / cap_gb) as f32
        } else {
            0.0_f32
        };
        let fill_frac = ratio.clamp(0.0_f32, 1.0_f32);
        let overflow = used_gb > 0.0 && used_gb > cap_gb;
        let bar_col = if overflow { p.coral } else { tone };
        let bar_ink = p.ink(bar_col);

        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 3.0_f32;
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(right_note)
                            .monospace()
                            .size(11.0_f32)
                            .color(if overflow { p.ink(p.coral) } else { p.muted }),
                    );
                    ui.with_layout(egui::Layout::left_to_right(Align::Center), |ui| {
                        ui.label(design::mono_bold("VRAM", 11.0_f32).color(p.text));
                    });
                });
            });
            let w = ui.available_width().max(40.0_f32);
            let (rect, _) = ui.allocate_exact_size(egui::vec2(w, 7.0_f32), Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(rect, 3.5_f32, p.plinth);
            if fill_frac > 0.005_f32 {
                let fill_w = (rect.width() * fill_frac).max(6.0_f32).min(rect.width());
                let fill_rect =
                    Rect::from_min_size(rect.min, egui::vec2(fill_w, rect.height()));
                painter.rect_filled(fill_rect, 3.5_f32, bar_ink);
            }
            let track_stroke = if overflow {
                p.border_for(p.coral)
            } else if dark {
                p.hairline
            } else {
                p.border.lerp_to_gamma(p.muted, 0.55_f32)
            };
            painter.rect_stroke(
                rect,
                3.5_f32,
                Stroke::new(0.75_f32, track_stroke),
                egui::StrokeKind::Inside,
            );
        });
    };

    let paint_ram_track = |ui: &mut Ui, ram_used: f64, tone: Color32| {
        let total_gb = hw.ram_total_gb.max(hw.ram_available_gb).max(0.1);
        let avail_gb = hw.ram_available_gb.clamp(0.0, total_gb);
        let os_used_gb = (total_gb - avail_gb).max(0.0);
        let overflow = ram_used > 0.0 && ram_used > hw.ram_available_gb;

        let narrow = ui.available_width() < 360.0_f32;
        let right_note = if req_gb > 0.0 {
            if narrow {
                format!(
                    "{ram_used:.1}G · {:.1}/{:.0}G free",
                    hw.ram_available_gb, hw.ram_total_gb
                )
            } else {
                format!(
                    "Model: {ram_used:.1} GB · {:.1} GB free / {:.1} GB",
                    hw.ram_available_gb, hw.ram_total_gb
                )
            }
        } else if narrow {
            format!("{:.1}/{:.0}G free", hw.ram_available_gb, hw.ram_total_gb)
        } else {
            format!("{:.1} GB free / {:.1} GB", hw.ram_available_gb, hw.ram_total_gb)
        };
        let model_ink = p.ink(if overflow { p.coral } else { tone });
        let os_fill = p
            .muted
            .gamma_multiply(if dark { 0.42_f32 } else { 0.62_f32 });

        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 3.0_f32;
            ui.horizontal(|ui| {
                ui.add(
                    egui::Label::new(design::mono_bold("SYSTEM RAM", 11.0_f32).color(p.text))
                        .extend(),
                );
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(&right_note)
                                .monospace()
                                .size(11.0_f32)
                                .color(if overflow { p.ink(p.coral) } else { p.muted }),
                        )
                        .truncate(),
                    );
                });
            });
            let w = ui.available_width().max(40.0_f32);
            let (rect, bar_resp) = ui.allocate_exact_size(egui::vec2(w, 7.0_f32), Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(rect, 3.5_f32, p.plinth);

            let os_frac = (os_used_gb / total_gb) as f32;
            let model_frac = (ram_used / total_gb) as f32;
            let mut os_w = (rect.width() * os_frac.clamp(0.0_f32, 1.0_f32)).min(rect.width());
            // Keep coral overflow visibly legible even when OS memory is near capacity.
            if overflow && rect.width() - os_w < 10.0_f32 {
                os_w = (rect.width() - 10.0_f32).max(0.0_f32);
            }
            if os_w > 1.0_f32 {
                let os_rect = Rect::from_min_size(rect.min, egui::vec2(os_w, rect.height()));
                let os_corners = egui::CornerRadius {
                    nw: 3,
                    sw: 3,
                    ne: if ram_used > 0.0 { 0 } else { 3 },
                    se: if ram_used > 0.0 { 0 } else { 3 },
                };
                painter.rect_filled(os_rect, os_corners, os_fill);
            }
            if ram_used > 0.0 {
                let model_left = rect.left() + os_w;
                let max_model_w = (rect.right() - model_left).max(0.0_f32);
                let model_w = if overflow {
                    max_model_w
                } else {
                    (rect.width() * model_frac.clamp(0.0_f32, 1.0_f32))
                        .max(4.0_f32)
                        .min(max_model_w)
                };
                if model_w > 0.5_f32 {
                    let model_rect = Rect::from_min_size(
                        Pos2::new(model_left, rect.top()),
                        egui::vec2(model_w, rect.height()),
                    );
                    let model_corners = egui::CornerRadius {
                        nw: if os_w > 1.0_f32 { 0 } else { 3 },
                        sw: if os_w > 1.0_f32 { 0 } else { 3 },
                        ne: 3,
                        se: 3,
                    };
                    painter.rect_filled(model_rect, model_corners, model_ink);
                }
                if os_w > 2.0_f32 && model_left < rect.right() - 1.0_f32 {
                    painter.line_segment(
                        [
                            Pos2::new(model_left, rect.top() + 0.5_f32),
                            Pos2::new(model_left, rect.bottom() - 0.5_f32),
                        ],
                        Stroke::new(1.0_f32, p.panel),
                    );
                }
            }
            let track_stroke = if overflow {
                p.border_for(p.coral)
            } else if dark {
                p.hairline
            } else {
                p.border.lerp_to_gamma(p.muted, 0.55_f32)
            };
            painter.rect_stroke(
                rect,
                3.5_f32,
                Stroke::new(0.75_f32, track_stroke),
                egui::StrokeKind::Inside,
            );

            let headroom_gb = (hw.ram_available_gb - ram_used).max(0.0);
            let over_gb = (ram_used - hw.ram_available_gb).max(0.0);
            let avail_display = hw.ram_available_gb;
            let total_display = hw.ram_total_gb;
            bar_resp.on_hover_ui(move |ui| {
                let tp = theme::palette(ui);
                ui.set_max_width(300.0_f32);
                ui.label(design::semibold("System RAM breakdown", 12.0_f32).color(tp.text));
                ui.label(
                    RichText::new(format!("OS & apps in use: {os_used_gb:.1} GB"))
                        .monospace()
                        .size(11.0_f32)
                        .color(tp.muted),
                );
                if ram_used > 0.0 {
                    ui.label(
                        RichText::new(format!("Selected model RAM: {ram_used:.1} GB"))
                            .monospace()
                            .size(11.0_f32)
                            .color(if overflow { tp.ink(tp.coral) } else { tp.text }),
                    );
                }
                if overflow {
                    ui.label(
                        RichText::new(format!(
                            "Exceeds free RAM by {over_gb:.1} GB ({avail_display:.1} GB free / {total_display:.1} GB)"
                        ))
                        .monospace()
                        .size(11.0_f32)
                        .color(tp.ink(tp.coral)),
                    );
                } else {
                    ui.label(
                        RichText::new(format!(
                            "Free headroom after load: {headroom_gb:.1} GB ({avail_display:.1} / {total_display:.1} GB)"
                        ))
                        .monospace()
                        .size(11.0_f32)
                        .color(tp.muted),
                    );
                }
            });
        });
    };

    let has_vram = hw.has_gpu() && hw.total_vram_gb > 0.0;
    let vram_used = if has_vram {
        req_gb * (f64::from(gpu_pct) / 100.0)
    } else {
        0.0
    };
    let ram_used = if has_vram {
        (req_gb - vram_used).max(0.0)
    } else {
        req_gb
    };

    let vram_tone = match fit {
        Some(ExecutionFit::GpuOptimal) => p.green,
        Some(ExecutionFit::GpuPartial) => p.amber,
        Some(ExecutionFit::TooLarge) => p.coral,
        _ => p.green,
    };
    let ram_tone = match fit {
        Some(ExecutionFit::CpuOptimal | ExecutionFit::GpuOptimal) => p.green,
        Some(ExecutionFit::CpuTight | ExecutionFit::GpuPartial) => p.amber,
        Some(ExecutionFit::TooLarge) => p.coral,
        None => p.accent,
    };

    let vram_note = if req_gb > 0.0 {
        format!("{vram_used:.1}/{:.0} GB · {gpu_pct}% GPU", hw.total_vram_gb)
    } else {
        format!("{:.0} GB VRAM", hw.total_vram_gb)
    };

    let avail_w = ui.available_width();
    if has_vram && avail_w >= 460.0_f32 {
        let gutter = 22.0_f32;
        let col_w = ((avail_w - gutter) * 0.5_f32).floor().max(120.0_f32);
        let prev_spacing_x = ui.spacing().item_spacing.x;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0_f32;
            let left_resp = ui.allocate_ui_with_layout(
                egui::vec2(col_w, 0.0_f32),
                egui::Layout::top_down(Align::LEFT),
                |ui| {
                    ui.spacing_mut().item_spacing.x = prev_spacing_x;
                    ui.set_width(col_w);
                    paint_vram_track(ui, vram_used, hw.total_vram_gb, &vram_note, vram_tone);
                },
            );
            let (gutter_rect, _) =
                ui.allocate_exact_size(egui::vec2(gutter, 1.0_f32), Sense::hover());
            let right_resp = ui.allocate_ui_with_layout(
                egui::vec2(col_w, 0.0_f32),
                egui::Layout::top_down(Align::LEFT),
                |ui| {
                    ui.spacing_mut().item_spacing.x = prev_spacing_x;
                    ui.set_width(col_w);
                    paint_ram_track(ui, ram_used, ram_tone);
                },
            );
            let top = left_resp
                .response
                .rect
                .top()
                .min(right_resp.response.rect.top())
                + 1.0_f32;
            let bottom = left_resp
                .response
                .rect
                .bottom()
                .max(right_resp.response.rect.bottom())
                - 1.0_f32;
            if bottom > top {
                let div_x = gutter_rect.center().x.round() + 0.5_f32;
                ui.painter().line_segment(
                    [Pos2::new(div_x, top), Pos2::new(div_x, bottom)],
                    Stroke::new(1.0_f32, p.hairline),
                );
            }
        });
    } else {
        if has_vram {
            paint_vram_track(ui, vram_used, hw.total_vram_gb, &vram_note, vram_tone);
            ui.add_space(5.0_f32);
        }
        paint_ram_track(ui, ram_used, ram_tone);
    }
}

/// Calm bottom lifecycle strip on the Hardware Instrument Plate.
fn paint_server_lifecycle_strip(
    ui: &mut Ui,
    status: Option<&LocalServerStatus>,
    detected_engine: Option<LocalServingEngine>,
    endpoint_base: &str,
    p: theme::Palette,
    _dark: bool,
) {
    let (dot_tone, label, detail_items): (Color32, String, Vec<String>) = match status {
        Some(st) if st.healthy => {
            let mut items = Vec::new();
            if let Some(model) = st.active_model.as_deref().filter(|s| !s.is_empty()) {
                items.push(model.to_owned());
            }
            if let Some(ms) = &st.state {
                items.push(format!(":{}", ms.port));
                items.push(format!("{}K ctx", ms.ctx_size / 1024));
                if ms.gpu_layers > 0 {
                    items.push(format!("{} GPU layers", ms.gpu_layers));
                } else {
                    items.push(format!("{} CPU threads", ms.threads));
                }
            } else if let Ok(parsed) = url::Url::parse(&st.endpoint_base) {
                if let Some(port) = parsed.port_or_known_default() {
                    items.push(format!(":{port}"));
                }
            }
            let engine_name = detected_engine
                .unwrap_or_else(|| st.detected_engine())
                .display_name();
            let lbl = if st.managed {
                format!("LIVE · {engine_name}")
            } else {
                format!("Connected · {engine_name}")
            };
            (p.green, lbl, items)
        }
        Some(st) => {
            let port = url::Url::parse(endpoint_base)
                .ok()
                .and_then(|u| u.port_or_known_default())
                .unwrap_or(DEFAULT_LOCAL_LLM_PORT);
            (
                p.amber,
                "STOPPED".to_owned(),
                vec![format!(":{port}"), scrub_secrets(&st.detail)],
            )
        }
        None => (
            p.teal,
            "PROBING".to_owned(),
            vec!["Checking loopback endpoint…".to_owned()],
        ),
    };

    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = egui::vec2(6.0, 3.0);
        let (dot_rect, _) = ui.allocate_exact_size(Vec2::splat(10.0_f32), Sense::hover());
        let dot_ink = p.ink(dot_tone);
        ui.painter()
            .circle_filled(dot_rect.center(), 4.5_f32, dot_ink.gamma_multiply(0.24_f32));
        ui.painter().circle_filled(dot_rect.center(), 2.6_f32, dot_ink);
        ui.label(design::mono_bold(label, 11.0_f32).color(dot_ink));
        for item in detail_items {
            ui.label(RichText::new("·").size(11.0_f32).color(p.muted));
            ui.add(
                egui::Label::new(
                    RichText::new(item)
                        .monospace()
                        .size(11.0_f32)
                        .color(p.muted),
                )
                .wrap(),
            );
        }
    });
}

/// Structured, pill-free 2-column model specimen row with constraining-pool 4px memory-fit bar
/// and right-aligned tok/s + runtime RAM telemetry. Returns `true` when clicked.
fn paint_model_specimen_row(
    ui: &mut Ui,
    m: &RankedLocalModel,
    selected: bool,
    editable: bool,
    hw: &LocalHardwareProfile,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let runnable = local_model_is_runnable(m, hw);
    let clickable = editable && runnable;
    let fit_tone = match m.estimate.fit {
        ExecutionFit::GpuOptimal => p.green,
        ExecutionFit::CpuOptimal => p.teal,
        ExecutionFit::GpuPartial | ExecutionFit::CpuTight => p.amber,
        ExecutionFit::TooLarge => p.coral,
    };
    let mem_line = match m.estimate.fit {
        ExecutionFit::GpuOptimal => format!("{:.1} GB VRAM · GPU", m.estimate.required_memory_gb),
        ExecutionFit::GpuPartial => format!("{:.1} GB Hybrid", m.estimate.required_memory_gb),
        ExecutionFit::CpuOptimal => format!("{:.1} GB RAM · CPU", m.estimate.required_memory_gb),
        ExecutionFit::CpuTight => format!("{:.1} GB RAM · Tight", m.estimate.required_memory_gb),
        ExecutionFit::TooLarge => format!(
            "{:.1} GB {}",
            m.estimate.required_memory_gb,
            if hw.has_gpu() { "VRAM/RAM" } else { "RAM" }
        ),
    };
    let constraining_pool_gb = match m.estimate.fit {
        ExecutionFit::GpuOptimal => hw.total_vram_gb,
        ExecutionFit::CpuOptimal | ExecutionFit::CpuTight => hw.ram_available_gb,
        ExecutionFit::GpuPartial => hw.total_vram_gb + hw.ram_available_gb,
        ExecutionFit::TooLarge => {
            if hw.has_gpu() && hw.total_vram_gb > 0.0 {
                hw.total_vram_gb + hw.ram_available_gb
            } else {
                hw.ram_available_gb
            }
        }
    };

    let base_fill = if selected {
        p.wash(p.teal)
    } else if !runnable {
        p.panel
            .gamma_multiply(if dark { 0.45_f32 } else { 0.55_f32 })
    } else if m.is_suggested_best {
        p.field
            .lerp_to_gamma(p.green, if dark { 0.055_f32 } else { 0.038_f32 })
    } else {
        Color32::TRANSPARENT
    };
    let base_stroke = if selected {
        Stroke::new(1.1_f32, p.border_for(p.teal))
    } else if !runnable {
        Stroke::new(0.65_f32, p.hairline.gamma_multiply(0.7_f32))
    } else if m.is_suggested_best {
        Stroke::new(0.9_f32, p.border_for(p.green))
    } else {
        Stroke::new(0.75_f32, p.hairline)
    };

    ui.push_id(&m.spec.model_id, |ui| {
        let mut prepared = egui::Frame::new()
            .fill(base_fill)
            .stroke(base_stroke)
            .corner_radius(6)
            .inner_margin(egui::Margin {
                left: 11,
                right: 10,
                top: 7,
                bottom: 7,
            })
            .begin(ui);
        {
            let ui = &mut prepared.content_ui;
            ui.set_min_width(ui.available_width());
            ui.style_mut().interaction.selectable_labels = false;

            let show_two_col = ui.available_width() >= 340.0_f32;
            let right_col_w = 132.0_f32;
            let draw_telemetry_lane = |ui: &mut Ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 3.0_f32;
                    let (tps_text, tps_col) = if !runnable {
                        ("Exceeds RAM".to_owned(), p.ink(p.coral))
                    } else if let Some(meas) = m.measured_decode_tok_s {
                        (format!("{meas:.1} tok/s ✓"), p.ink(p.green))
                    } else {
                        (
                            format!("~{:.1} tok/s", m.estimate.estimated_decode_tok_s),
                            p.text,
                        )
                    };
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        ui.label(design::mono_bold(tps_text, 11.5_f32).color(tps_col));
                    });
                    // Inline 4px memory-fit bar scaled against this row's actual constraining memory pool.
                    let bar_w = ui.available_width().max(48.0_f32);
                    let (bar_rect, _) =
                        ui.allocate_exact_size(egui::vec2(bar_w, 4.0_f32), Sense::hover());
                    if dark {
                        ui.painter().rect_filled(bar_rect, 2.0_f32, p.plinth);
                    } else {
                        ui.painter().rect(
                            bar_rect,
                            2.0_f32,
                            p.plinth,
                            Stroke::new(0.75_f32, p.border.lerp_to_gamma(p.muted, 0.55_f32)),
                            egui::StrokeKind::Inside,
                        );
                    }
                    let ratio = if constraining_pool_gb > 0.05 {
                        (m.estimate.required_memory_gb / constraining_pool_gb) as f32
                    } else {
                        1.0_f32
                    };
                    let fill_w = (bar_rect.width() * ratio.clamp(0.06_f32, 1.0_f32))
                        .min(bar_rect.width());
                    ui.painter().rect_filled(
                        Rect::from_min_size(bar_rect.min, egui::vec2(fill_w, bar_rect.height())),
                        2.0_f32,
                        p.ink(fit_tone),
                    );
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&mem_line)
                                    .monospace()
                                    .size(10.5_f32)
                                    .color(if runnable { p.muted } else { p.ink(p.coral) }),
                            )
                            .truncate()
                            .selectable(false),
                        );
                    });
                });
            };

            let draw_identity_lane = |ui: &mut Ui| {
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0_f32;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 2.0);
                        let marker = if selected { "●" } else { "○" };
                        ui.label(
                            design::semibold(marker, 13.0_f32).color(if selected {
                                p.ink(if m.is_suggested_best { p.green } else { p.teal })
                            } else {
                                p.muted
                            }),
                        );
                        ui.label(
                            design::semibold(&m.spec.display_name, 13.0_f32)
                                .color(if runnable { p.text } else { p.muted }),
                        );
                        if m.running {
                            design::pill_tag(ui, "LIVE", p.green, true, true);
                        } else if m.is_suggested_best {
                            design::pill_tag(ui, "BEST", p.green, true, false);
                        } else if m.downloaded {
                            design::pill_tag(ui, "CACHED", p.teal, true, false);
                        }
                    });
                    let params = if m.spec.is_moe() {
                        format!(
                            "{:.1}B ({:.1}B MoE)",
                            m.spec.total_params_b, m.spec.active_params_b
                        )
                    } else {
                        format!("{:.1}B", m.spec.total_params_b)
                    };
                    let mut detail_line = format!(
                        "{} · {} · {:.1} GB dl · {}K ctx",
                        m.spec.quant,
                        params,
                        m.spec.size_gb(),
                        m.estimate.recommended_ctx_size / 1024
                    );
                    if !runnable && !m.estimate.fit_note.is_empty() {
                        detail_line.push_str(" · ");
                        detail_line.push_str(&m.estimate.fit_note);
                    } else if m.measured_decode_tok_s.is_some() {
                        detail_line.push_str(" · measured");
                    }
                    ui.add(
                        egui::Label::new(
                            RichText::new(detail_line)
                                .size(11.0_f32)
                                .color(if runnable { p.muted } else { p.ink(p.coral) }),
                        )
                        .truncate()
                        .selectable(false),
                    );
                });
            };

            if show_two_col {
                let avail = ui.available_width();
                let left_w = (avail - right_col_w - 10.0_f32).max(120.0_f32);
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0_f32;
                    ui.allocate_ui_with_layout(
                        egui::vec2(left_w, 0.0_f32),
                        egui::Layout::top_down(Align::LEFT),
                        |ui| {
                            ui.set_min_width(left_w);
                            draw_identity_lane(ui);
                        },
                    );
                    ui.allocate_ui_with_layout(
                        egui::vec2(right_col_w, 0.0_f32),
                        egui::Layout::top_down(Align::RIGHT),
                        |ui| {
                            ui.set_min_width(right_col_w);
                            draw_telemetry_lane(ui);
                        },
                    );
                });
            } else {
                draw_identity_lane(ui);
                ui.add_space(4.0_f32);
                draw_telemetry_lane(ui);
            }
        }

        let row_resp = prepared.allocate_space(ui);
        let mut interact = ui.interact(
            row_resp.rect,
            ui.id().with("specimen-row-click"),
            if clickable {
                Sense::click()
            } else {
                Sense::hover()
            },
        );
        if clickable {
            interact = interact.on_hover_cursor(egui::CursorIcon::PointingHand);
            if !selected && (interact.hovered() || ui.rect_contains_pointer(row_resp.rect)) {
                prepared.frame.fill = p.hover.gamma_multiply(if dark { 0.78_f32 } else { 0.68_f32 });
                prepared.frame.stroke = Stroke::new(
                    1.0_f32,
                    p.border.lerp_to_gamma(p.muted, 0.45_f32),
                );
            }
        } else if editable && !runnable {
            interact = interact.on_hover_cursor(egui::CursorIcon::NotAllowed);
        }
        prepared.paint(ui);
        if (m.is_suggested_best || selected) && row_resp.rect.height() > 14.0_f32 {
            let spine_col = if m.is_suggested_best {
                p.ink(p.green)
            } else {
                p.ink(p.teal)
            };
            let spine = Rect::from_min_max(
                Pos2::new(row_resp.rect.left() + 2.0_f32, row_resp.rect.top() + 6.0_f32),
                Pos2::new(
                    row_resp.rect.left() + 4.5_f32,
                    row_resp.rect.bottom() - 6.0_f32,
                ),
            );
            ui.painter().rect_filled(spine, 1.5_f32, spine_col);
        }
        interact = interact.on_hover_ui(|ui| show_benchmark_tooltip(ui, m, runnable));
        let clicked = clickable && interact.clicked();
        if clicked {
            ui.ctx().request_repaint();
        }
        clicked
    })
    .inner
}

/// 4-stage live download & server startup stepper card. Returns `true` when Cancel is clicked.
fn paint_download_progress_card(
    ui: &mut Ui,
    prog: &PullProgress,
    cancelling: bool,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let phase_l = prog.phase.to_ascii_lowercase();
    let msg_l = prog.message.to_ascii_lowercase();
    let active_stage: usize = if phase_l.contains("live") || phase_l.contains("ready") {
        3
    } else if phase_l.contains("server")
        || phase_l.contains("start")
        || phase_l.contains("boot")
        || phase_l.contains("health")
        || msg_l.contains("starting llama")
        || msg_l.contains("waiting for")
    {
        2
    } else if phase_l.contains("model")
        || phase_l.contains("download")
        || phase_l.contains("gguf")
        || prog.total_bytes.is_some()
        || prog.downloaded_bytes > 0
    {
        1
    } else {
        0
    };

    let mut cancel_clicked = false;
    let card_resp = egui::Frame::new()
        .fill(p.panel)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(8)
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());

            // 4-Stage Stepper Header
            let stages = [
                ("01", "Runtime"),
                ("02", "Model GGUF"),
                ("03", "Server"),
                ("04", "Live"),
            ];
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 3.0);
                for (idx, (num, title)) in stages.iter().enumerate() {
                    if idx > 0 {
                        ui.label(RichText::new("→").size(11.0_f32).color(p.muted));
                    }
                    let done = idx < active_stage;
                    let current = idx == active_stage;
                    if done {
                        ui.label(
                            design::mono_bold(format!("✓ {title}"), 11.0_f32)
                                .color(p.ink(p.green)),
                        );
                    } else if current {
                        design::inline_calm_spinner(ui, 11.0_f32, p.accent);
                        ui.label(
                            design::mono_bold(format!("{num} {title}"), 11.0_f32)
                                .color(p.ink(p.accent)),
                        );
                    } else {
                        ui.label(
                            RichText::new(format!("{num} {title}"))
                                .monospace()
                                .size(11.0_f32)
                                .color(p.muted),
                        );
                    }
                }
            });

            ui.add_space(7.0_f32);

            // Custom 8px Painted Progress Track
            let track_w = ui.available_width().max(60.0_f32);
            let (track_rect, _) =
                ui.allocate_exact_size(egui::vec2(track_w, 8.0_f32), Sense::hover());
            let painter = ui.painter();
            let track_stroke = if dark {
                p.hairline
            } else {
                p.border.lerp_to_gamma(p.muted, 0.55_f32)
            };
            painter.rect(
                track_rect,
                4.0_f32,
                p.plinth,
                Stroke::new(0.75_f32, track_stroke),
                egui::StrokeKind::Inside,
            );
            let fill_col = p.ink(if cancelling { p.amber } else { p.accent });
            if let Some(pct) = prog.pct() {
                let fill_w = (track_rect.width() * pct).max(6.0_f32).min(track_rect.width());
                let fill_rect =
                    Rect::from_min_size(track_rect.min, egui::vec2(fill_w, track_rect.height()));
                painter.rect_filled(fill_rect, 4.0_f32, fill_col);
                if fill_rect.width() > 8.0_f32 {
                    painter.line_segment(
                        [
                            Pos2::new(fill_rect.left() + 3.0_f32, fill_rect.top() + 1.2_f32),
                            Pos2::new(fill_rect.right() - 3.0_f32, fill_rect.top() + 1.2_f32),
                        ],
                        Stroke::new(1.0_f32, p.specular),
                    );
                }
            } else {
                // Calm stage-weighted indeterminate bar (driven by the active spinner repaint cadence)
                let stage_frac = ((active_stage as f32) + 0.5_f32) / 4.0_f32;
                let fill_w = (track_rect.width() * stage_frac).clamp(16.0_f32, track_rect.width());
                let fill_rect =
                    Rect::from_min_size(track_rect.min, egui::vec2(fill_w, track_rect.height()));
                painter.rect_filled(fill_rect, 4.0_f32, fill_col.gamma_multiply(0.72_f32));
            }

            ui.add_space(6.0_f32);

            // Crisp Telemetry + Right-Aligned [Cancel]
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add_enabled_ui(!cancelling, |ui| {
                            theme::ghost_btn(ui, if cancelling { "Cancelling…" } else { "Cancel" })
                        })
                        .inner
                        .clicked()
                    {
                        cancel_clicked = true;
                    }
                    ui.with_layout(egui::Layout::left_to_right(Align::Center), |ui| {
                        let telemetry = format_pull_telemetry(prog);
                        ui.add(
                            egui::Label::new(
                                RichText::new(telemetry)
                                    .monospace()
                                    .size(11.0_f32)
                                    .color(p.text),
                            )
                            .wrap(),
                        );
                    });
                });
            });
        })
        .response;
    design::specimen_card_chrome(
        ui.painter(),
        card_resp.rect,
        8.0_f32,
        Some(p.accent),
        p,
        dark,
    );
    cancel_clicked
}

fn format_pull_telemetry(prog: &PullProgress) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    if let (Some(total), Some(pct)) = (prog.total_bytes.filter(|&t| t > 0), prog.pct()) {
        let dl = prog.downloaded_bytes as f64 / GB;
        let tot = total as f64 / GB;
        let mut s = format!("{dl:.2}/{tot:.2} GB ({:.0}%)", pct * 100.0);
        if prog.speed_bytes_per_sec > 1024.0 {
            let speed_mb = prog.speed_bytes_per_sec / MB;
            let rem_bytes = total.saturating_sub(prog.downloaded_bytes) as f64;
            let eta_secs = (rem_bytes / prog.speed_bytes_per_sec).ceil() as u64;
            s.push_str(&format!(" · {speed_mb:.1} MB/s · ETA {}", fmt_eta(eta_secs)));
        }
        s
    } else if !prog.message.trim().is_empty() {
        scrub_secrets(&prog.message)
    } else {
        "Preparing local runtime…".to_owned()
    }
}

fn fmt_eta(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn compact_hf_refresh_error(err: &str) -> String {
    let scrubbed = scrub_secrets(err);
    let lower = scrubbed.to_ascii_lowercase();
    if lower.contains("429") || lower.contains("rate limit") {
        "HF refresh rate-limited (using cached & curated catalog)".to_owned()
    } else if lower.contains("401") || lower.contains("403") {
        "HF refresh auth error (using cached & curated catalog)".to_owned()
    } else if lower.contains("timeout")
        || lower.contains("dns")
        || lower.contains("connect")
        || lower.contains("error sending request")
    {
        "HF Hub offline (using cached & curated catalog)".to_owned()
    } else {
        let first_line = scrubbed.lines().next().unwrap_or(&scrubbed).trim();
        if first_line.is_empty() {
            "HF refresh unavailable (using cached & curated catalog)".to_owned()
        } else {
            let short: String = first_line.chars().take(72).collect();
            if first_line.chars().count() > 72 {
                format!("HF refresh unavailable: {short}…")
            } else {
                format!("HF refresh unavailable: {short}")
            }
        }
    }
}

fn diagnose_local_llm_error(err: &str) -> (&'static str, &'static str) {
    let lower = err.to_ascii_lowercase();
    if lower.contains("disk") || lower.contains("no space") || lower.contains("enospc") {
        (
            "Insufficient free disk space",
            "Free space in your local model cache or choose a smaller quantization from the gallery.",
        )
    } else if lower.contains("401") || lower.contains("403") || lower.contains("gated") {
        (
            "Hugging Face repository requires authentication",
            "Set HF_TOKEN in your environment for gated repos, or choose an open-access GGUF model.",
        )
    } else if lower.contains("404") || lower.contains("not found") {
        (
            "Model file or release asset not found",
            "Verify the repository slug and GGUF filename, or click Re-probe server.",
        )
    } else if lower.contains("address already in use") || lower.contains("eaddrinuse") {
        (
            "Local port is already in use",
            "Stop the existing server or pick another loopback port under Advanced local endpoint.",
        )
    } else if lower.contains("out of memory") || lower.contains("cuda") && lower.contains("alloc") {
        (
            "Model exceeded available GPU/RAM memory",
            "Enable 'Runnable only' and select a smaller quantization that fits your readiness meter.",
        )
    } else if lower.contains("loopback") {
        (
            "Endpoint must remain on loopback",
            "Use http://127.0.0.1:<port>/v1 or http://localhost:<port>/v1.",
        )
    } else if lower.contains("timeout") || lower.contains("dns") || lower.contains("connect") {
        (
            "Could not reach Hugging Face or loopback server",
            "Check your network connection or click Re-probe server to inspect local status.",
        )
    } else {
        ("Local LLM setup failed", "")
    }
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn strip_hf_prefix(raw: &str) -> &str {
    let mut s = raw.trim();
    for prefix in [
        "https://huggingface.co/",
        "http://huggingface.co/",
        "huggingface.co/",
        "hf/",
    ] {
        if let Some(rest) = strip_prefix_ignore_ascii_case(s, prefix) {
            s = rest;
        }
    }
    if let Some((head, _)) = s.split_once(['?', '#']) {
        s = head;
    }
    for marker in ["/tree/", "/blob/", "/resolve/"] {
        if let Some(idx) = s.to_ascii_lowercase().find(marker) {
            s = &s[..idx];
        }
    }
    s.trim_matches('/')
}

fn search_tokens(query: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    for raw in query.split_whitespace() {
        let cleaned = strip_hf_prefix(raw).to_ascii_lowercase();
        if !cleaned.is_empty() {
            tokens.push(cleaned);
        }
    }
    tokens
}

fn model_matches_tokens(spec: &LocalModelSpec, tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return true;
    }
    let display = spec.display_name.to_ascii_lowercase();
    let model_id = spec.model_id.to_ascii_lowercase();
    let hf_repo = spec.hf_repo.to_ascii_lowercase();
    let hf_file = spec.hf_file.to_ascii_lowercase();
    let quant = spec.quant.to_ascii_lowercase();
    let notes = spec.notes.to_ascii_lowercase();

    tokens.iter().all(|tok| {
        display.contains(tok)
            || model_id.contains(tok)
            || hf_repo.contains(tok)
            || hf_file.contains(tok)
            || quant.contains(tok)
            || notes.contains(tok)
    })
}

fn benchmark_tooltip(m: &RankedLocalModel) -> String {
    let mut lines = Vec::new();
    if !m.spec.hf_repo.trim().is_empty() {
        lines.push(format!("Repo: {}", m.spec.hf_repo));
    }
    if let Some(meas) = m.measured_decode_tok_s {
        lines.push(format!("Measured locally: {meas:.1} tok/s decode"));
        lines.push(format!(
            "Community baseline: ~{:.1} tok/s decode · ~{:.0} tok/s prefill",
            m.estimate.estimated_decode_tok_s, m.estimate.estimated_prefill_tok_s
        ));
    } else {
        lines.push(format!(
            "Estimated throughput: ~{:.1} tok/s decode · ~{:.0} tok/s prefill",
            m.estimate.estimated_decode_tok_s, m.estimate.estimated_prefill_tok_s
        ));
    }
    if !m.estimate.matched_profile.is_empty() {
        lines.push(format!("Matched profile: {}", m.estimate.matched_profile));
    }
    if !m.estimate.benchmark_source.is_empty() {
        lines.push(format!("Source: {}", m.estimate.benchmark_source));
    }
    if !m.estimate.confidence.is_empty() {
        lines.push(format!("Confidence: {}", m.estimate.confidence));
    }
    if !m.spec.notes.trim().is_empty() {
        lines.push(String::new());
        lines.push(m.spec.notes.trim().to_owned());
    }
    lines.join("\n")
}

fn show_benchmark_tooltip(ui: &mut Ui, m: &RankedLocalModel, runnable: bool) {
    let tip_p = theme::palette(ui);
    ui.set_max_width(340.0_f32);
    if !runnable {
        let reason = if m.estimate.fit_note.trim().is_empty() {
            format!(
                "Cannot select: requires {:.1} GB, which exceeds your detected hardware memory.",
                m.estimate.required_memory_gb.max(m.spec.size_gb())
            )
        } else {
            format!(
                "Cannot select: {} — choose a smaller quantization or enable 'Runnable only'.",
                m.estimate.fit_note.trim()
            )
        };
        ui.add(
            egui::Label::new(design::semibold(reason, 11.5_f32).color(tip_p.ink(tip_p.coral)))
                .wrap(),
        );
        ui.add_space(4.0_f32);
    }
    ui.add(
        egui::Label::new(
            RichText::new(benchmark_tooltip(m))
                .size(12.0_f32)
                .color(tip_p.text),
        )
        .wrap(),
    );
}

fn contains_rp_tag(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    for (idx, _) in lower.match_indices("rp") {
        let prev_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let next_is_sep_or_end = bytes
            .get(idx + 2)
            .is_none_or(|&b| !b.is_ascii_alphanumeric());
        if prev_ok && next_is_sep_or_end {
            return true;
        }
    }
    false
}

fn is_filtered_recommendation_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    const BLOCKED: [&str; 7] = [
        "abliterated",
        "uncensored",
        "heretic",
        "unbound",
        "nsfw",
        "roleplay",
        "erotica",
    ];
    BLOCKED.iter().any(|kw| lower.contains(kw)) || contains_rp_tag(&lower)
}

fn is_filtered_local_spec(spec: &LocalModelSpec) -> bool {
    is_filtered_recommendation_text(&spec.model_id)
        || is_filtered_recommendation_text(&spec.display_name)
        || is_filtered_recommendation_text(&spec.hf_repo)
        || is_filtered_recommendation_text(&spec.hf_file)
        || is_filtered_recommendation_text(&spec.notes)
}

fn sanitize_local_suggested_best(ranked: &mut [RankedLocalModel]) {
    let mut has_clean_best = false;
    for item in ranked.iter_mut() {
        if item.is_suggested_best {
            if !item.estimate.fit.runnable() || is_filtered_local_spec(&item.spec) {
                item.is_suggested_best = false;
                if item.badge.as_deref() == Some("SUGGESTED BEST") {
                    item.badge = None;
                }
            } else {
                has_clean_best = true;
            }
        }
    }
    if !has_clean_best {
        if let Some(best) = ranked
            .iter_mut()
            .find(|m| m.estimate.fit.runnable() && !is_filtered_local_spec(&m.spec))
        {
            best.is_suggested_best = true;
            best.badge = Some("SUGGESTED BEST".into());
        }
    }
}

fn local_model_is_runnable(m: &RankedLocalModel, hw: &LocalHardwareProfile) -> bool {
    if !m.estimate.fit.runnable() {
        return false;
    }
    let req = m.estimate.required_memory_gb.max(m.spec.size_gb());
    if !req.is_finite() || req <= 0.0 {
        return true;
    }
    let hw_known = (hw.ram_total_gb.is_finite() && hw.ram_total_gb > 0.5)
        || (hw.total_vram_gb.is_finite() && hw.total_vram_gb > 0.5);
    if !hw_known {
        return true;
    }
    let is_unified = !hw.gpus.is_empty() && hw.gpus.iter().all(|g| g.unified_memory);
    let ram_budget = if hw.ram_available_gb.is_finite() && hw.ram_available_gb > 0.0 {
        hw.ram_available_gb
    } else if hw.ram_total_gb.is_finite() && hw.ram_total_gb > 0.5 {
        hw.ram_total_gb * 0.5
    } else {
        0.0
    };
    let max_usable = if hw.has_gpu() && hw.total_vram_gb > 0.5 {
        if is_unified {
            hw.total_vram_gb
        } else {
            hw.total_vram_gb + ram_budget
        }
    } else {
        ram_budget
    };
    req <= max_usable
}

/// High-contrast opaque 1-click toggle chip (for served models and endpoint presets).
fn toggle_chip(
    ui: &mut Ui,
    label: &str,
    selected: bool,
    enabled: bool,
    tone: Color32,
    p: theme::Palette,
) -> egui::Response {
    toggle_chip_sized(ui, label, selected, enabled, tone, p, 11.5_f32, 24.0_f32, 5)
}

#[allow(clippy::too_many_arguments)]
fn toggle_chip_sized(
    ui: &mut Ui,
    label: &str,
    selected: bool,
    enabled: bool,
    tone: Color32,
    p: theme::Palette,
    font_size: f32,
    min_h: f32,
    corner_radius: u8,
) -> egui::Response {
    let fill = if selected {
        p.panel
            .lerp_to_gamma(tone, if p.dark { 0.28 } else { 0.18 })
    } else {
        p.header
    };
    let ink = if selected {
        p.ink_on(tone, fill)
    } else {
        p.text
    };
    let border = if selected {
        p.border
            .lerp_to_gamma(ink, if p.dark { 0.55 } else { 0.45 })
    } else {
        p.border
    };
    let text = if selected {
        design::semibold(label, font_size).color(ink)
    } else {
        design::medium(label, font_size).color(ink)
    };
    let btn = egui::Button::new(text)
        .fill(fill)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(corner_radius)
        .min_size(egui::vec2(0.0_f32, min_h))
        .wrap_mode(egui::TextWrapMode::Extend);
    let resp = ui.add_enabled(enabled, btn);
    if resp.clicked() {
        ui.ctx().request_repaint();
    }
    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}
