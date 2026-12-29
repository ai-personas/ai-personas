//! Native workspace for editable persona models. Inspection uses a read-only
//! snapshot; controls retain the same runtime entry points as the terminal.
use super::{
    artifacts, design, document, file_desk,
    theme::{self, Icon},
};
use ai_personas::{
    neural::cli::{self, Command},
    persona_model::{FeatureContract, Tensor},
};
use eframe::egui::{self, Color32, FontId, RichText, Stroke, Ui};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::PathBuf,
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};
mod character;
mod atlas;
mod character_paths;
mod revision_uses;
mod comparisons;
mod explorer;
pub(crate) mod data;
mod home_index;
mod geom;
mod radar;
mod widgets;
mod overview;
mod home_live;
mod home_navigation;
mod delivery_desk;
mod delivery_reader;
mod pdf_pages;
mod print_preview;
mod file_history;
mod delivery_followups;
mod brief_terms;
mod edition_review;
mod dialogs;
mod export;
mod life;
mod question_history;
mod role_receipts;
mod relationships;
mod library_search;
mod asset_feedback;
mod finding_notice;
mod package_reviews;
mod requested_activities;
mod inbox;
mod outside_lookup;
mod input_files;
mod operator_desk;
mod intake;
mod live_board;
mod live_composer;
mod message_links;
mod message_receipt;
mod rejection;
mod activity_sources;
mod people;
mod mesh_profile;
mod artifact_library;
mod edition_library;
use edition_library::ArtifactView;
mod workspace;
mod workspace_find;
mod usage;
mod responsibilities;
mod agreements;
mod render;
mod command_bench;
mod stage;
use stage::{Focus, Tool};

const TEAL: Color32 = Color32::from_rgb(103, 198, 185);
const PURPLE: Color32 = Color32::from_rgb(172, 150, 221);

/// Process-global monotonic generation counter so reopening the same workspace
/// in-process never collides with static caches keyed by `(canonical_root, snapshot_generation)`.
static NEXT_SNAPSHOT_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

fn next_snapshot_generation() -> u64 {
    NEXT_SNAPSHOT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Process-global monotonic decision-list generation counter so derived caches
/// invalidate in O(1) even after `character_decisions` hits its 256..=320 eviction cap
/// or when a workspace is reopened in-process.
static NEXT_DECISIONS_GENERATION: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

fn next_decisions_generation() -> u64 {
    NEXT_DECISIONS_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Safely subtract an offset from a monotonic `Instant` without panicking on
/// low-uptime containers/VMs where `Instant::now() < offset`.
fn checked_sub_instant(now: Instant, offset: Duration) -> Instant {
    now.checked_sub(offset).unwrap_or(now)
}
#[derive(Serialize, Deserialize)]
#[serde(default)]
struct Layout {
    focus: Focus,
    delivery: String,
    dark: bool,
    scale: f32,
}
impl Default for Layout {
    fn default() -> Self {
        Self {
            focus: Focus::None,
            delivery: String::new(),
            dark: true,
            scale: 1.0_f32,
        }
    }
}
use dialogs::Dialog;
pub(in crate::desktop::neural) struct PendingConnectionOverride {
    pub personas: Vec<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub reason: String,
}
pub(in crate::desktop::neural) struct ColabLaunchNotice {
    pub target_hw: String,
    pub short_model: String,
    pub already_running_match: bool,
    pub is_switch: bool,
    pub same_vm_switch: bool,
}
pub(in crate::desktop::neural) fn access_mode_route_badge(
    mode: ai_personas::provider::AccessMode,
) -> &'static str {
    use ai_personas::provider::AccessMode;
    match mode {
        AccessMode::ChatgptOAuth | AccessMode::SiwcOAuth => "Codex",
        AccessMode::PlatformApiKey => "OpenAI",
        AccessMode::OpenRouterApiKey => "OpenRouter",
        AccessMode::AnthropicApiKey => "Anthropic",
        AccessMode::OpenCodeApiKey => "OpenCode",
        AccessMode::LocalLlm => "Local LLM",
        AccessMode::ColabCli => "Google Colab",
        AccessMode::GeminiApiKey => "Gemini API",
        AccessMode::RemoteEndpoint => "Remote",
        AccessMode::Acp => "ACP",
    }
}
fn format_connection_notice(
    mode: ai_personas::provider::AccessMode,
    v: &Value,
    default_suffix: &str,
) -> String {
    let badge = access_mode_route_badge(mode);
    if let Some(m) = v["models_updated"]["model"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        let e = v["models_updated"]["effort"].as_str().unwrap_or("");
        if e.is_empty() {
            format!("{badge} connected · updated personas to {m}")
        } else {
            format!("{badge} connected · updated personas to {m} ({e})")
        }
    } else if let Some(m) = v["personas_changed"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|entry| entry["model"].as_str())
        .filter(|s| !s.is_empty())
    {
        format!("{badge} connected · updated personas to {m}")
    } else if let Some(m) = v["model"].as_str().filter(|s| !s.is_empty()) {
        format!("{badge} connected · updated personas to {m}")
    } else {
        format!("{badge} connected · {default_suffix}")
    }
}
pub(in crate::desktop::neural) fn colab_short_model_label(
    model_id: &str,
    hf_file: Option<&str>,
) -> String {
    if let Some(file) = hf_file.map(str::trim).filter(|f| !f.is_empty()) {
        let base = file.rsplit('/').next().unwrap_or(file);
        if let Some(stripped) = base
            .strip_suffix(".gguf")
            .or_else(|| base.strip_suffix(".GGUF"))
        {
            if !stripped.is_empty() {
                return stripped.to_owned();
            }
        }
        return base.to_owned();
    }
    let trimmed = model_id.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let without_hf = trimmed
        .strip_prefix("hf/")
        .or_else(|| trimmed.strip_prefix("HF/"))
        .unwrap_or(trimmed);
    without_hf
        .rsplit('/')
        .next()
        .unwrap_or(without_hf)
        .to_owned()
}
fn query_runtime_paused_persona_scopes(root: &std::path::Path) -> (bool, Vec<String>) {
    let Ok(db) = data::open(root) else {
        return (false, Vec::new());
    };
    let mut global_paused = false;
    let mut scopes = Vec::new();
    let Ok(mut stmt) = db.prepare(
        "SELECT c.scope, c.state,
                json_extract(CAST(o.bytes AS TEXT), '$.origin.kind')
         FROM controls c
         LEFT JOIN heads h ON h.kind = 'control' AND h.id = c.scope
         LEFT JOIN objects o ON o.digest = h.digest
         WHERE c.state != 'running'
         ORDER BY c.scope",
    ) else {
        return (false, Vec::new());
    };
    if let Ok(rows) = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
        ))
    }) {
        for row in rows.flatten() {
            let (scope, state, origin_kind) = row;
            if matches!(scope.as_str(), "global" | "admission") {
                global_paused = true;
            } else if scope.starts_with("persona:")
                && state == "paused"
                && origin_kind.as_deref() == Some("runtime")
            {
                scopes.push(scope);
            }
        }
    }
    (global_paused, scopes)
}
fn query_paused_controls_json(root: &std::path::Path) -> Vec<Value> {
    let Ok(db) = data::open(root) else {
        return Vec::new();
    };
    let Ok(mut stmt) = db.prepare(
        "SELECT scope, state FROM controls WHERE state != 'running' ORDER BY scope",
    ) else {
        return Vec::new();
    };
    stmt.query_map([], |r| {
        Ok(serde_json::json!({
            "scope": r.get::<_, String>(0)?,
            "state": r.get::<_, String>(1)?,
        }))
    })
    .ok()
    .into_iter()
    .flatten()
    .flatten()
    .collect()
}
enum PollSignal {
    WakeNow,
    Prioritize(data::BackfillPriority),
    Stop,
}
/// Deref-transparent wrapper allowing background worker structs to be moved
/// onto the `ui-drop-reaper` thread during `on_exit`/`Drop` without blocking
/// the UI thread on `JoinHandle::join()` and without altering sibling call sites.
pub(super) struct DeferredWorker<T>(Option<T>);
impl<T> DeferredWorker<T> {
    fn new(value: T) -> Self {
        Self(Some(value))
    }
    fn take_inner(this: &mut Self) -> Option<T> {
        this.0.take()
    }
    fn is_live(this: &Self) -> bool {
        this.0.is_some()
    }
}
impl<T> std::ops::Deref for DeferredWorker<T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("worker accessed after shutdown")
    }
}
impl<T> std::ops::DerefMut for DeferredWorker<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().expect("worker accessed after shutdown")
    }
}
struct RequestedActivitiesSigilCache {
    snapshot_generation: u64,
    work_filter: Option<String>,
    sigils: BTreeMap<String, design::PersonaSigilSpec>,
}
const PERSONA_SIGIL_CACHE_MAX_WORKS: usize = 16;
#[derive(Default)]
struct PersonaSigilCache {
    key: (u64, u64, usize, usize, u64),
    global: BTreeMap<String, design::PersonaSigilSpec>,
    by_work: BTreeMap<String, BTreeMap<String, design::PersonaSigilSpec>>,
}
fn runner_workers_sig(obs: &ai_personas::neural::live::RunnerObservation) -> u64 {
    fn mix(h: &mut u64, bytes: &[u8]) {
        const PRIME: u64 = 0x0000_0100_0000_01b3;
        let mut acc = *h;
        for &b in bytes {
            acc ^= u64::from(b);
            acc = acc.wrapping_mul(PRIME);
        }
        acc ^= 0xff;
        acc = acc.wrapping_mul(PRIME);
        *h = acc;
    }
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    match obs {
        ai_personas::neural::live::RunnerObservation::Unobserved => mix(&mut h, &[0]),
        ai_personas::neural::live::RunnerObservation::Unavailable { .. } => mix(&mut h, &[1]),
        ai_personas::neural::live::RunnerObservation::Observed { workers, .. } => {
            mix(&mut h, &[2]);
            for (pid, work) in workers {
                mix(&mut h, pid.as_bytes());
                mix(&mut h, work.as_bytes());
            }
        }
    }
    h
}
fn write_layout_atomic(root: &std::path::Path, bytes: &[u8]) {
    use std::io::Write;
    let path = root.join("desktop-layout.json");
    if let Ok(mut tmp) = tempfile::Builder::new()
        .prefix(".desktop-layout-")
        .suffix(".json")
        .tempfile_in(root)
    {
        if tmp.write_all(bytes).is_ok() && tmp.as_file().sync_all().is_ok() {
            let _ = tmp.persist(&path);
        }
    }
}
#[derive(PartialEq, Eq)]
enum RunnerSig {
    Unobserved,
    Observed {
        id: String,
        watch: bool,
        started_at: i64,
        process_id: u32,
        workers: BTreeMap<String, String>,
        finish_requested_by: Option<String>,
    },
    Unavailable(String),
}
impl RunnerSig {
    fn from_obs(obs: &ai_personas::neural::live::RunnerObservation) -> Self {
        match obs {
            ai_personas::neural::live::RunnerObservation::Unobserved => Self::Unobserved,
            ai_personas::neural::live::RunnerObservation::Observed {
                session,
                workers,
                finish_requested_by,
            } => Self::Observed {
                id: session.id.clone(),
                watch: session.watch,
                started_at: session.started_at,
                process_id: session.process_id,
                workers: workers.clone(),
                finish_requested_by: finish_requested_by.clone(),
            },
            ai_personas::neural::live::RunnerObservation::Unavailable { reason } => {
                Self::Unavailable(reason.clone())
            }
        }
    }
}
#[derive(Debug, PartialEq, Eq)]
enum TextSig {
    Exact(String),
    TailHash(u64),
}

fn fnv1a_tail_chars(text: &str, max_chars: usize) -> u64 {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let start_byte = text
        .char_indices()
        .rev()
        .nth(max_chars.saturating_sub(1))
        .map_or(0, |(idx, _)| idx);
    let mut h = FNV_OFFSET;
    for &b in &text.as_bytes()[start_byte..] {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    h
}

fn quantize_sw_stream_bytes(bytes: u64, is_4k: bool) -> u64 {
    let small_step = if is_4k { 256 } else { 64 };
    let large_step = if is_4k { 512 } else { 102 };
    if bytes < 1024 {
        bytes / small_step
    } else {
        (1024 / small_step) + (bytes - 1024) / large_step
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct StreamSigEntry {
    id: String,
    stream_bytes: u64,
    is_recent_5s: bool,
    is_fresh_30s: bool,
    reply_draft: Option<(TextSig, bool)>,
    live_preview: Option<TextSig>,
    live_reasoning: Option<TextSig>,
    live_peer_target: Option<String>,
    live_peer_text: Option<TextSig>,
    live_kind: Option<ai_personas::neural::live::LivePreviewKind>,
    workcell_model: Option<String>,
    workcell_model_name: Option<String>,
    workcell_execution_surface: Option<String>,
    workcell_execution_transport: Option<String>,
    workcell_failover_reason: Option<String>,
}
pub(crate) type StreamSig = Vec<StreamSigEntry>;
pub(crate) fn stream_sigs(
    streams: &BTreeMap<String, ai_personas::neural::live::Progress>,
    now_ts: i64,
) -> StreamSig {
    let sw_gl = design::is_software_gl();
    let is_4k = sw_gl && design::framebuffer_pixels() >= 6_000_000;
    streams
        .iter()
        .map(|(id, p)| {
            let age = now_ts.saturating_sub(p.observed_at);
            let stream_bytes = if sw_gl {
                quantize_sw_stream_bytes(p.stream_bytes, is_4k)
            } else {
                p.stream_bytes
            };
            let encode_str = |s: &str| {
                if sw_gl {
                    TextSig::TailHash(fnv1a_tail_chars(s, 320))
                } else {
                    TextSig::Exact(s.to_owned())
                }
            };
            let encode_text = |opt: &Option<String>| opt.as_deref().map(encode_str);
            StreamSigEntry {
                id: id.clone(),
                stream_bytes,
                is_recent_5s: p.observed_at > 0 && age <= 5,
                is_fresh_30s: p.observed_at > 0 && age <= 30,
                reply_draft: p
                    .reply_draft
                    .as_ref()
                    .map(|d| (encode_str(&d.text), d.truncated)),
                live_preview: encode_text(&p.live_preview),
                live_reasoning: encode_text(&p.live_reasoning),
                live_peer_target: p.live_peer_target.clone(),
                live_peer_text: encode_text(&p.live_peer_text),
                live_kind: p.live_kind,
                workcell_model: p.workcell_model.clone(),
                workcell_model_name: p.workcell_model_name.clone(),
                workcell_execution_surface: p.workcell_execution_surface.clone(),
                workcell_execution_transport: p.workcell_execution_transport.clone(),
                workcell_failover_reason: p.workcell_failover_reason.clone(),
            }
        })
        .collect()
}
enum Update {
    Status(Result<Box<data::Refresh>, String>),
    Done { result: Result<Value, String>, start_workspace: bool },
    BenchDone(Result<Value, String>),
    RoleDone(String, Result<Value, String>),
    LiveMessage(live_composer::SubmissionResult),
    RunDone(Result<Value, String>),
    Preview(u64, Result<data::Preview, String>),
    Saved(u64, Result<String, String>),
    ColabModelSynced { changed: bool, ready_notice: Option<String> },
}
pub struct App {
    pub(super) show_library: bool,
    pub(super) switch_workspace: Option<PathBuf>,
    operator: String,
    operator_desk: operator_desk::Launcher,
    root: PathBuf,
    pub(in crate::desktop::neural) canonical_root: PathBuf,
    snapshot: data::Snapshot,
    pub(super) delta_ledger_worker: DeferredWorker<super::delta::ledger::LedgerWorker>,
    pub(super) delta_ledger: Arc<super::delta::FileRevisionLedger>,
    pub(super) delta_service: DeferredWorker<super::delta::service::DeltaService>,
    pub(super) flow_worker: DeferredWorker<crate::desktop::flow::FlowWorker>,
    pub(super) flow_ledger: Arc<crate::desktop::flow::FlowLedger>,
    pub(super) flow_details: crate::desktop::flow::FlowDetailCache,
    drop_tx: mpsc::Sender<Box<dyn std::any::Any + Send>>,
    layout_save_tx: Option<mpsc::Sender<(PathBuf, Vec<u8>)>>,
    layout_save_thread: Option<std::thread::JoinHandle<()>>,
    snapshot_generation: u64,
    decisions_generation: u64,
    requested_activities_sigils: Option<RequestedActivitiesSigilCache>,
    persona_sigil_cache: std::cell::RefCell<PersonaSigilCache>,
    exiting_to_workspace_or_library: bool,
    events: Vec<Value>,
    home_index: Arc<home_index::Index>,
    workspace_find: workspace_find::Finder,
    delivery_desk: delivery_desk::Desk,
    pub(in crate::desktop::neural) delivery_reader: delivery_reader::DeliveryReader,
    file_history: file_history::History,
    delivery_followups: delivery_followups::Panel,
    runner_observation: ai_personas::neural::live::RunnerObservation,
    was_external_runner_observed: bool,
    toolchain: ai_personas::neural::context::WorkspaceToolchain,
    character_decisions: Vec<Value>,
    cursor: i64,
    tx: mpsc::Sender<Update>,
    rx: mpsc::Receiver<Update>,
    polling: bool,
    poll_tx: Option<mpsc::Sender<PollSignal>>,
    last_poll: Instant,
    last_poll_sent: Instant,
    running: bool,
    following: Option<(Option<String>, Arc<std::sync::atomic::AtomicBool>)>,
    busy: bool,
    closing: bool,
    error: Option<String>,
    notice: String,
    layout: Layout,
    stage: stage::Stage,
    focus: Focus,
    tool: Option<Tool>,
    work: String,
    persona: String,
    profile_view: people::ProfileView,
    profile_files: people::AuthoredFiles,
    profile_briefs: people::ReceivedBriefs,
    profile_images: people::VisualHistory,
    inbox: inbox::Inbox,
    live_board: live_board::Board,
    live_composer: live_composer::Composer,
    message_receipt: message_receipt::Window,
    rejection: Option<rejection::Reader>,
    activity_sources: activity_sources::Window,
    intake: Option<intake::Window>,
    dialog: Option<Dialog>,
    dialog_scroll_identity: Option<egui::Id>,
    submitting_dialog: bool,
    submitting_dialog_variant: Option<std::mem::Discriminant<Dialog>>,
    pub(in crate::desktop::neural) pending_connection_override: Option<PendingConnectionOverride>,
    pub(in crate::desktop::neural) pending_colab_launch_info: Option<ColabLaunchNotice>,
    pub(in crate::desktop::neural) restore_global_after_colab_switch: bool,
    colab_boot_was_in_flight: bool,
    colab_launch_dispatched_at: Option<Instant>,
    colab_launch_prior_started_unix: Option<u64>,
    colab_sync_last_checked: Option<Instant>,
    colab_sync_in_flight: bool,
    has_colab_persona: bool,
    pub(in crate::desktop::neural) fabric: crate::desktop::fabric::StudioFabricState,
    last_workcell_refresh: Option<Instant>,
    workcell_refresh_pending: bool,
    font_atlas_reset_for_oversize: bool,
    last_font_atlas_reset: Option<Instant>,
    auto_bind_attempted: bool,
    last_synced_colab_session: Option<(u64, String, String)>,
    last_synced_colab_started_unix: Option<u64>,
    last_synced_colab_endpoint_id: Option<String>,
    last_synced_colab_model_id: Option<String>,
    asset_filter: String,
    asset_owner: String,
    asset_work: String,
    retired_assets: bool,
    artifact_mode: ArtifactView,
    edition_list: edition_library::List,
    artifact_folders: super::folder_nav::Folders,
    selected_reference: String,
    reference_input: String,
    library_search: library_search::Window,
    asset_feedback: asset_feedback::Window,
    package_reviews: package_reviews::Desk,
    finding_notice: Option<finding_notice::Reader>,
    requested_activities: requested_activities::Window,
    mesh_profile: mesh_profile::Window,
    command_bench: command_bench::Bench,
    usage: usage::Panel,
    llm_tracker: super::llm_tracker::TrackerController,
    quota_banner_dismissed: Option<String>,
    responsibilities: responsibilities::Board,
    agreement_book: agreements::Book,
    preview_generation: u64,
    preview_package: Option<String>,
    preview_member: Option<artifacts::MemberTarget>,
    preview_pending: bool,
    preview_metadata: Value,
    print_preview: Option<print_preview::Preview>,
    print_worker: print_preview::Worker,
    viewer: artifacts::Viewer,
    files: artifacts::Viewer,
    character_tab: usize,
    atlas: atlas::Panel,
    comparison_filter: usize,
    encounter: comparisons::Encounter,
    explorer: explorer::Explorer,
    life_filter: usize,
    development_anchor: String,
    development_filter: usize,
    development_all_work: bool,
    development_scope: (String, String),
    question_history: question_history::History,
    role_receipts: Option<role_receipts::Window>,
    relationships: relationships::Panel,
    character_paths: character_paths::Window,
    revision_uses: revision_uses::Panel,
    character_input: character::InputView,
    parameter_filter: String,
    tensor_filter: String,
    export_dialog: Option<export::Dialog>,
    export_generation: u64,
}
fn operator_call(root:&std::path::Path,operator:&str,command:Command,request:Option<&str>)->Result<Value,String>{
    if cli::is_mutation_command(&command) {
        return cli::execute_mutation_sync(root, operator, command, request).map_err(|e| e.to_string());
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    runtime.block_on(cli::execute_with_request(root,operator,command,request)).map_err(|e|e.to_string())
}
impl App {
    pub fn new(
        ctx: &egui::Context,
        root: PathBuf,
        gl: Option<&Arc<eframe::glow::Context>>,
        operator: String,
    ) -> Self {
        design::init_gl_renderer(gl.map(|g| &**g));
        let operator = operator.trim().to_owned();
        let folder = stage::workspace_name(&root);
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
            "{operator} | {folder} - Persona Studio"
        )));
        let canonical_root = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
        theme::install_fonts(ctx);
        egui_extras::install_image_loaders(ctx);
        let layout = std::fs::read(root.join("desktop-layout.json"))
            .ok()
            .and_then(|b| serde_json::from_slice::<Layout>(&b).ok())
            .unwrap_or_else(|| Layout {
                dark: ctx.style().visuals.dark_mode,
                scale: ctx.zoom_factor().clamp(0.8_f32, 1.5_f32),
                ..Layout::default()
            });
        theme::apply(ctx, layout.dark, layout.scale);
        let (tx, rx) = mpsc::channel();
        let initial_poll = Instant::now();
        let delta_ledger_worker =
            super::delta::ledger::LedgerWorker::spawn(root.clone(), ctx.clone());
        let delta_ledger = Arc::new(super::delta::FileRevisionLedger::default());
        let delta_service =
            super::delta::service::DeltaService::new(root.clone(), ctx.clone());
        let flow_worker = crate::desktop::flow::FlowWorker::spawn(root.clone(), ctx.clone());
        let flow_ledger = Arc::new(crate::desktop::flow::FlowLedger::default());
        let flow_details = crate::desktop::flow::FlowDetailCache::new();
        let (drop_tx, drop_rx) = mpsc::channel::<Box<dyn std::any::Any + Send>>();
        let _ = std::thread::Builder::new()
            .name("ui-drop-reaper".into())
            .spawn(move || {
                #[cfg(all(target_os = "linux", target_env = "gnu"))]
                let mut last_trim: Option<Instant> = None;
                while let Ok(item) = drop_rx.recv() {
                    drop(item);
                    while let Ok(more) = drop_rx.try_recv() {
                        drop(more);
                    }
                    #[cfg(all(target_os = "linux", target_env = "gnu"))]
                    if last_trim.is_none_or(|t| t.elapsed() >= Duration::from_secs(20)) {
                        unsafe {
                            libc::malloc_trim(0);
                        }
                        last_trim = Some(Instant::now());
                    }
                }
            });
        let (layout_save_tx, layout_save_rx) = mpsc::channel::<(PathBuf, Vec<u8>)>();
        let layout_save_thread = std::thread::Builder::new()
            .name("layout-saver".into())
            .spawn(move || {
                let mut pending: Vec<(PathBuf, Vec<u8>)> = Vec::new();
                while let Ok(first) = layout_save_rx.recv() {
                    pending.clear();
                    pending.push(first);
                    while let Ok((save_root, bytes)) = layout_save_rx.try_recv() {
                        if let Some(slot) = pending.iter_mut().find(|(r, _)| r == &save_root) {
                            slot.1 = bytes;
                        } else {
                            pending.push((save_root, bytes));
                        }
                    }
                    for (save_root, bytes) in pending.drain(..) {
                        write_layout_atomic(&save_root, &bytes);
                    }
                }
            })
            .ok();
        let layout_save_tx = layout_save_thread.is_some().then_some(layout_save_tx);
        Self {
            show_library: false,
            switch_workspace: None,
            operator,
            operator_desk: Default::default(),
            root: root.clone(),
            canonical_root,
            snapshot: Default::default(),
            delta_ledger_worker: DeferredWorker::new(delta_ledger_worker),
            delta_ledger,
            delta_service: DeferredWorker::new(delta_service),
            flow_worker: DeferredWorker::new(flow_worker),
            flow_ledger,
            flow_details,
            drop_tx,
            layout_save_tx,
            layout_save_thread,
            snapshot_generation: next_snapshot_generation(),
            decisions_generation: next_decisions_generation(),
            requested_activities_sigils: None,
            persona_sigil_cache: Default::default(),
            exiting_to_workspace_or_library: false,
            events: vec![],
            home_index: Arc::new(Default::default()),
            workspace_find: Default::default(),
            delivery_desk: delivery_desk::Desk::new(gl),
            delivery_reader: delivery_reader::DeliveryReader::new(root.clone()),
            file_history: Default::default(),
            delivery_followups: Default::default(),
            runner_observation: Default::default(),
            was_external_runner_observed: false,
            toolchain: Default::default(),
            character_decisions: vec![],
            cursor: 0,
            tx,
            rx,
            polling: true,
            poll_tx: None,
            last_poll: initial_poll,
            last_poll_sent: initial_poll,
            running: false,
            following: None,
            busy: false,
            closing: false,
            error: None,
            notice: String::new(),
            focus: layout.focus.clone(),
            layout,
            stage: Default::default(),
            tool: None,
            work: String::new(),
            persona: String::new(),
            profile_view: Default::default(),
            profile_files: Default::default(),
            profile_briefs: Default::default(),
            profile_images: Default::default(),
            inbox: Default::default(),
            live_board: Default::default(),
            live_composer: Default::default(),
            message_receipt: Default::default(),
            rejection: None,
            activity_sources: Default::default(),
            intake: None,
            dialog: None,
            dialog_scroll_identity: None,
            submitting_dialog: false,
            submitting_dialog_variant: None,
            pending_connection_override: None,
            pending_colab_launch_info: None,
            restore_global_after_colab_switch: false,
            colab_boot_was_in_flight: false,
            colab_launch_dispatched_at: None,
            colab_launch_prior_started_unix: None,
            colab_sync_last_checked: None,
            colab_sync_in_flight: false,
            has_colab_persona: false,
            fabric: {
                let mut f = crate::desktop::fabric::StudioFabricState::default();
                f.set_workspace_root(root.clone());
                f.refresh_async();
                f
            },
            last_workcell_refresh: None,
            workcell_refresh_pending: false,
            font_atlas_reset_for_oversize: false,
            last_font_atlas_reset: None,
            auto_bind_attempted: false,
            last_synced_colab_session: None,
            last_synced_colab_started_unix: None,
            last_synced_colab_endpoint_id: None,
            last_synced_colab_model_id: None,
            asset_filter: String::new(),
            asset_owner: String::new(),
            asset_work: String::new(),
            retired_assets: false,
            artifact_mode: ArtifactView::Retained,
            edition_list: Default::default(),
            artifact_folders: Default::default(),
            selected_reference: String::new(),
            reference_input: String::new(),
            library_search: Default::default(),
            asset_feedback: Default::default(),
            package_reviews: Default::default(),
            finding_notice: None,
            requested_activities: Default::default(),
            mesh_profile: Default::default(),
            command_bench: Default::default(),
            usage: Default::default(),
            llm_tracker: super::llm_tracker::TrackerController::new(Some(root), None),
            quota_banner_dismissed: None,
            responsibilities: Default::default(),
            agreement_book: Default::default(),
            preview_generation: 0,
            preview_package: None,
            preview_member: None,
            preview_pending: false,
            preview_metadata: Value::Null,
            print_preview: None,
            print_worker: Default::default(),
            viewer: artifacts::Viewer::new(ctx, gl),
            files: artifacts::Viewer::new(ctx, gl),
            character_tab: 0,
            atlas: Default::default(),
            comparison_filter: 0,
            encounter: Default::default(),
            explorer: explorer::Explorer::default(),
            life_filter: 0,
            development_anchor: String::new(),
            development_filter: 0,
            development_all_work: false,
            development_scope: (String::new(), String::new()),
            question_history: Default::default(),
            role_receipts: None,
            relationships: Default::default(),
            character_paths: Default::default(),
            revision_uses: Default::default(),
            character_input: Default::default(),
            parameter_filter: String::new(),
            tensor_filter: String::new(),
            export_dialog: None,
            export_generation: 0,
        }
    }
    fn poll(&mut self, ctx: &egui::Context) {
        if self.poll_tx.is_none() {
            let (poll_tx, signal_rx) = mpsc::channel::<PollSignal>();
            let wake_tx = poll_tx.clone();
            let (root, tx, ctx) = (self.root.clone(), self.tx.clone(), ctx.clone());
            self.polling = true;
            let now = Instant::now();
            self.last_poll = now;
            self.last_poll_sent = now;
            self.poll_tx = Some(poll_tx);
            // Persistent off-thread DB & runner monitor: wakes `egui` ONLY when observable
            // workspace state (`data_version`/cursor/controls, runner observation, live streams,
            // toolchain, or error state) changes — achieving true 0.0 Hz UI idle on static workspaces.
            std::thread::spawn(move || {
                let wake_queued = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let wake_queued_cb = Arc::clone(&wake_queued);
                ai_personas::neural::live::register_studio_wakeup(
                    &root,
                    std::sync::Arc::new(move || {
                        if !wake_queued_cb.swap(true, std::sync::atomic::Ordering::SeqCst)
                            && wake_tx.send(PollSignal::WakeNow).is_err()
                        {
                            wake_queued_cb.store(false, std::sync::atomic::Ordering::Release);
                        }
                    }),
                );
                let mut monitor = data::Monitor::default();
                let mut stage_builder = stage::Builder::default();
                let mut home_index_builder = home_index::Builder::default();
                let mut last_status = Value::Null;
                let mut after: i64 = 0;
                const MAX_KNOWN_DECISIONS: usize = 512;
                let mut known_decisions: BTreeSet<String> = BTreeSet::new();
                let mut known_decisions_order: VecDeque<String> = VecDeque::new();
                let mut active: Vec<Value> = Vec::new();
                let mut active_effects: Vec<Value> = Vec::new();
                let mut delivered_once = false;
                let mut last_hydration_complete = false;
                let mut last_events_complete = false;
                let mut fast_burst_until: Option<Instant> = None;
                let mut last_runner: Option<RunnerSig> = None;
                let mut last_streams: StreamSig = Vec::new();
                let mut last_toolchain: Option<ai_personas::neural::context::WorkspaceToolchain> =
                    None;
                let mut last_error: Option<String> = None;

                loop {
                    wake_queued.store(false, std::sync::atomic::Ordering::SeqCst);
                    let last_refresh_at = Instant::now();
                    let result = monitor
                        .refresh(&root, after, &known_decisions, &active)
                        .map_err(|e| e.to_string());
                    let (sleep_dur, wake_pace_interval) = match result {
                        Ok(mut fresh) => {
                            if let Some(snap) = fresh.snapshot.as_ref() {
                                after = after.max(snap.cursor);
                                if !snap.is_backfill_only {
                                    active = snap.active.clone();
                                    active_effects = snap.active_effects.clone();
                                }
                                for decision in &snap.character_decisions {
                                    let inv = s(decision, "invocation");
                                    if !inv.is_empty() && known_decisions.insert(inv.to_owned()) {
                                        known_decisions_order.push_back(inv.to_owned());
                                        while known_decisions.len() > MAX_KNOWN_DECISIONS {
                                            if let Some(oldest) = known_decisions_order.pop_front() {
                                                known_decisions.remove(&oldest);
                                            } else {
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                            let now_ts = ai_personas::neural::now();
                            let runner_sig = RunnerSig::from_obs(&fresh.runner);
                            let streams_sig = stream_sigs(&fresh.streams, now_ts);
                            let toolchain_changed = match fresh.toolchain.as_ref() {
                                Some(tc) if last_toolchain.as_ref() == Some(tc) => {
                                    fresh.toolchain = None;
                                    false
                                }
                                Some(tc) => {
                                    last_toolchain = Some(tc.clone());
                                    true
                                }
                                None => false,
                            };
                            let runner_observed = matches!(
                                &fresh.runner,
                                ai_personas::neural::live::RunnerObservation::Observed { .. }
                            );
                            let has_active_worker = matches!(
                                &fresh.runner,
                                ai_personas::neural::live::RunnerObservation::Observed {
                                    workers,
                                    ..
                                } if !workers.is_empty()
                            );
                            let has_dispatched_call = runner_observed
                                && active.iter().any(|call| {
                                    matches!(
                                        call["state"].as_str(),
                                        Some("dispatched" | "probe_dispatched")
                                    )
                                });
                            let has_live_effect = runner_observed
                                && active_effects.iter().any(|effect| {
                                    matches!(
                                        effect["state"].as_str(),
                                        Some("pending" | "dispatched")
                                    )
                                });
                            let has_active_workcell_stream = fresh.streams.iter().any(|(k, p)| {
                                k.starts_with("workcell:")
                                    && p.observed_at > 0
                                    && now_ts.saturating_sub(p.observed_at) <= 5
                            });
                            let has_recent_workcell_stream = fresh.streams.iter().any(|(k, p)| {
                                k.starts_with("workcell:")
                                    && p.observed_at > 0
                                    && now_ts.saturating_sub(p.observed_at) <= 30
                            });
                            let has_direct_stream = has_active_worker
                                || has_dispatched_call
                                || has_live_effect
                                || fresh.streams.iter().any(|(k, p)| {
                                    !k.starts_with("workcell:")
                                        && p.observed_at > 0
                                        && now_ts.saturating_sub(p.observed_at) <= 5
                                });
                            let workcell_only = !has_direct_stream && has_active_workcell_stream;
                            let is_live = has_direct_stream || has_active_workcell_stream;
                            if is_live {
                                fast_burst_until = None;
                            }
                            let any_pending = (runner_observed
                                && (!active.is_empty() || !active_effects.is_empty()))
                                || has_recent_workcell_stream;
                            let in_burst =
                                fast_burst_until.is_some_and(|until| Instant::now() < until);
                            let err_cleared = last_error.take().is_some();
                            let pending_backfill = monitor.has_pending_backfill();
                            let runner_changed = last_runner.as_ref() != Some(&runner_sig);
                            let streams_changed = last_streams != streams_sig;
                            let changed = !delivered_once
                                || err_cleared
                                || fresh.snapshot.is_some()
                                || runner_changed
                                || streams_changed
                                || toolchain_changed;
                            if changed {
                                let first_delivery = !delivered_once;
                                delivered_once = true;
                                last_runner = Some(runner_sig);
                                last_streams = streams_sig;

                                let mut snap_is_backfill_only = false;
                                let mut snap_has_events = false;
                                let mut snap_hydration_complete = false;
                                let mut hydration_just_completed = false;
                                let mut events_just_completed = false;

                                if let Some(snap) = fresh.snapshot.as_ref() {
                                    snap_is_backfill_only = snap.is_backfill_only;
                                    snap_has_events =
                                        !snap.older_events.is_empty() || !snap.events.is_empty();
                                    snap_hydration_complete = snap.hydration.is_complete();
                                    hydration_just_completed =
                                        !last_hydration_complete && snap_hydration_complete;
                                    events_just_completed =
                                        !last_events_complete && snap.hydration.events_complete;
                                    last_hydration_complete = snap_hydration_complete;
                                    last_events_complete = snap.hydration.events_complete;

                                    // Pure character_decisions backfill chunks affect neither
                                    // HomeIndex nor StageModel; leave `home_index = None` so
                                    // we skip cloning/rebuilding it.
                                    if !snap.is_backfill_only || snap_has_events {
                                        let status_ref = if snap.is_backfill_only {
                                            &last_status
                                        } else {
                                            &snap.status
                                        };
                                        fresh.home_index = Some(home_index_builder.build(
                                            status_ref,
                                            &snap.older_events,
                                            &snap.events,
                                            snap.event_seeds
                                                .as_ref()
                                                .map(|seeds| &seeds.work_agg),
                                        ));
                                    }
                                    if !pending_backfill || snap.hydration.events_complete {
                                        last_status = Value::Null;
                                    } else if !snap.is_backfill_only {
                                        last_status = snap.status.clone();
                                    }
                                }

                                let rebuild_stage = first_delivery
                                    || err_cleared
                                    || runner_changed
                                    || streams_changed
                                    || (fresh.snapshot.is_some()
                                        && (!snap_is_backfill_only
                                            || snap_has_events
                                            || hydration_just_completed
                                            || events_just_completed));
                                if rebuild_stage {
                                    fresh.stage = Some(stage_builder.build(
                                        fresh.snapshot.as_ref(),
                                        &fresh.runner,
                                        &fresh.streams,
                                    ));
                                }

                                // Keep background decision-only backfill silent (0.0 Hz) on
                                // Stage; wake the UI once events advance, hydration finishes,
                                // or live runner/stream/toolchain state changes.
                                let should_repaint = first_delivery
                                    || err_cleared
                                    || runner_changed
                                    || streams_changed
                                    || toolchain_changed
                                    || !snap_is_backfill_only
                                    || snap_has_events
                                    || snap_hydration_complete
                                    || events_just_completed;

                                if tx.send(Update::Status(Ok(Box::new(fresh)))).is_err() {
                                    break;
                                }
                                if should_repaint {
                                    design::request_data_repaint(&ctx);
                                }
                            }
                            let sw_gl = design::is_software_gl();
                            let pixels = design::framebuffer_pixels();
                            let base_live = design::software_gl_stream_interval();
                            let min_live_interval =
                                if sw_gl && workcell_only && pixels >= 6_000_000 {
                                    base_live.max(Duration::from_millis(1000))
                                } else {
                                    base_live
                                };
                            let dur = if pending_backfill {
                                Duration::from_millis(if sw_gl { 50 } else { 15 })
                            } else if is_live || in_burst {
                                min_live_interval
                            } else if any_pending {
                                if sw_gl {
                                    min_live_interval.max(Duration::from_millis(350))
                                } else {
                                    Duration::from_millis(250)
                                }
                            } else {
                                Duration::from_millis(2000)
                            };
                            (dur, min_live_interval)
                        }
                        Err(e) => {
                            let changed =
                                !delivered_once || last_error.as_deref() != Some(e.as_str());
                            if changed {
                                delivered_once = true;
                                last_error = Some(e.clone());
                                last_runner = Some(RunnerSig::Unavailable(e.clone()));
                                last_streams.clear();
                                if tx.send(Update::Status(Err(e))).is_err() {
                                    break;
                                }
                                design::request_data_repaint(&ctx);
                            }
                            (
                                Duration::from_millis(450),
                                design::software_gl_stream_interval(),
                            )
                        }
                    };
                    let mut wake_pending = false;
                    let mut immediate_prioritize = false;
                    let mut stopped = false;
                    let apply_signal = |sig: PollSignal,
                                        monitor: &mut data::Monitor,
                                        fast_burst_until: &mut Option<Instant>,
                                        wake_pending: &mut bool,
                                        immediate_prioritize: &mut bool,
                                        stopped: &mut bool| {
                        match sig {
                            PollSignal::Stop => *stopped = true,
                            PollSignal::WakeNow => {
                                *fast_burst_until =
                                    Some(Instant::now() + Duration::from_millis(400));
                                *wake_pending = true;
                            }
                            PollSignal::Prioritize(prio) => {
                                monitor.prioritize(prio);
                                *immediate_prioritize = true;
                            }
                        }
                    };
                    match signal_rx.recv_timeout(sleep_dur) {
                        Ok(sig) => {
                            apply_signal(
                                sig,
                                &mut monitor,
                                &mut fast_burst_until,
                                &mut wake_pending,
                                &mut immediate_prioritize,
                                &mut stopped,
                            );
                            while !stopped {
                                match signal_rx.try_recv() {
                                    Ok(next) => apply_signal(
                                        next,
                                        &mut monitor,
                                        &mut fast_burst_until,
                                        &mut wake_pending,
                                        &mut immediate_prioritize,
                                        &mut stopped,
                                    ),
                                    Err(mpsc::TryRecvError::Empty) => break,
                                    Err(mpsc::TryRecvError::Disconnected) => {
                                        stopped = true;
                                        break;
                                    }
                                }
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => stopped = true,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                    if stopped {
                        break;
                    }
                    if wake_pending && !immediate_prioritize {
                        while let Some(rem) =
                            wake_pace_interval.checked_sub(last_refresh_at.elapsed())
                        {
                            if rem.is_zero() {
                                break;
                            }
                            match signal_rx.recv_timeout(rem) {
                                Ok(sig) => {
                                    apply_signal(
                                        sig,
                                        &mut monitor,
                                        &mut fast_burst_until,
                                        &mut wake_pending,
                                        &mut immediate_prioritize,
                                        &mut stopped,
                                    );
                                    if stopped || immediate_prioritize {
                                        break;
                                    }
                                }
                                Err(mpsc::RecvTimeoutError::Disconnected) => {
                                    stopped = true;
                                    break;
                                }
                                Err(mpsc::RecvTimeoutError::Timeout) => break,
                            }
                        }
                        if stopped {
                            break;
                        }
                        while !stopped {
                            match signal_rx.try_recv() {
                                Ok(next) => apply_signal(
                                    next,
                                    &mut monitor,
                                    &mut fast_burst_until,
                                    &mut wake_pending,
                                    &mut immediate_prioritize,
                                    &mut stopped,
                                ),
                                Err(mpsc::TryRecvError::Empty) => break,
                                Err(mpsc::TryRecvError::Disconnected) => {
                                    stopped = true;
                                    break;
                                }
                            }
                        }
                        if stopped {
                            break;
                        }
                    }
                }
            });
            return;
        }
        self.nudge_monitor_if_requested();
    }
    fn defer_drop<T: Send + 'static>(&self, value: T) {
        let _ = self.drop_tx.send(Box::new(value));
    }
    fn prioritize_backfill(&self, priority: data::BackfillPriority) {
        if let Some(tx) = &self.poll_tx {
            let _ = tx.send(PollSignal::Prioritize(priority));
        }
    }
    fn nudge_monitor(&mut self) {
        self.last_poll = Instant::now();
        self.last_poll_sent = self.last_poll;
        if let Some(tx) = &self.poll_tx {
            let _ = tx.send(PollSignal::WakeNow);
        }
    }
    fn mark_poll_stale(&mut self) {
        self.last_poll = checked_sub_instant(Instant::now(), Duration::from_secs(3));
        if self.last_poll == self.last_poll_sent {
            self.nudge_monitor();
        }
    }
    fn nudge_monitor_if_requested(&mut self) {
        if self.last_poll != self.last_poll_sent {
            self.last_poll_sent = self.last_poll;
            if let Some(tx) = &self.poll_tx {
                let _ = tx.send(PollSignal::WakeNow);
            }
        }
    }
    fn stop_monitor(&mut self) {
        if let Some(tx) = self.poll_tx.take() {
            let _ = tx.send(PollSignal::Stop);
        }
    }

    pub(crate) fn start_work_run(&mut self, ctx: &egui::Context, work: &str) {
        let work = work.trim();
        if work.is_empty() || self.closing {
            return;
        }
        self.select_activity(work);
        self.focus = Focus::Work(work.to_owned());
        self.live_board.show_activity(work);
        if self.running
            || self.following.is_some()
            || matches!(
                self.runner_observation,
                ai_personas::neural::live::RunnerObservation::Observed { .. }
            )
        {
            self.error = Some("Another runner is already active in this workspace.".into());
            return;
        }
        if self.busy {
            self.error = Some("Finish the current workspace action before starting a run.".into());
            return;
        }
        self.spawn_follow(ctx, None);
    }

    pub(super) fn runner_observed(&self) -> bool {
        matches!(
            self.runner_observation,
            ai_personas::neural::live::RunnerObservation::Observed { .. }
        )
    }

    pub(super) fn paused_controls_for_target(
        &self,
        work: &str,
        persona: Option<&str>,
    ) -> Vec<String> {
        let mut scopes = Vec::new();
        for control in self.records("controls") {
            if control["state"] == "running" {
                continue;
            }
            let scope = s(control, "scope");
            let matches = matches!(scope, "global" | "admission")
                || (!work.is_empty() && scope.strip_prefix("work:") == Some(work))
                || persona.is_some_and(|p| !p.is_empty() && scope.strip_prefix("persona:") == Some(p));
            if matches && !scopes.iter().any(|existing| existing == scope) {
                scopes.push(scope.to_owned());
            }
        }
        scopes
    }

    fn paused_scopes_from_result(&self, v: &Value) -> Vec<String> {
        let mut scopes = Vec::new();
        let mut push_paused = |control: &Value| {
            if control["state"] == "running" {
                return;
            }
            let scope = s(control, "scope");
            if !scope.is_empty() && !scopes.iter().any(|existing| existing == scope) {
                scopes.push(scope.to_owned());
            }
        };
        if let Some(controls) = v["scheduling_controls"].as_array() {
            for c in controls {
                push_paused(c);
            }
            return scopes;
        }
        if let Some(requests) = v["decision_requests"].as_array() {
            for req in requests {
                if let Some(controls) = req["scheduling_controls"].as_array() {
                    for c in controls {
                        push_paused(c);
                    }
                }
            }
            return scopes;
        }
        let just_enabled = (v["state"] == "running").then(|| s(v, "scope"));
        let work = s(v, "work");
        let target_persona = v["resumed"]
            .as_str()
            .or_else(|| v["target"].as_str());
        for scope in self.paused_controls_for_target(work, target_persona) {
            if just_enabled != Some(scope.as_str())
                && !scopes.iter().any(|existing| existing == &scope)
            {
                scopes.push(scope);
            }
        }
        scopes
    }

    fn start_follow(&mut self, ctx: &egui::Context, work: Option<String>) {
        if !self.can_start_run() { return; }
        self.spawn_follow(ctx, work);
    }

    fn spawn_follow(&mut self, ctx: &egui::Context, work: Option<String>) {
        let finish=Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (root,tx,ctx)=(self.root.clone(),self.tx.clone(),ctx.clone());
        self.running=true;
        self.notice.clear();
        self.error=None;
        self.following=Some((work.clone(),finish.clone()));
        self.nudge_monitor();
        std::thread::spawn(move ||{
            let worker_threads = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
                .clamp(4, 8);
            let result = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(worker_threads)
                .enable_all()
                .build()
                .map_err(|e| e.to_string())
                .and_then(|runtime| {
                    runtime
                        .block_on(async {
                            match work {
                                Some(work) => {
                                    ai_personas::neural::runner::follow_activity(
                                        &root, &work, &finish,
                                    )
                                    .await
                                }
                                None => {
                                    ai_personas::neural::runner::follow_workspace(&root, &finish)
                                        .await
                                }
                            }
                        })
                        .map_err(|e| e.to_string())
                });
            let _=tx.send(Update::RunDone(result));ctx.request_repaint();
        });
    }

    fn finish_following(&self) {
        if let Some((_,finish))=&self.following { finish.store(true,std::sync::atomic::Ordering::Release); }
    }

    pub(super) fn request_finish_active_run(&mut self, ctx: &egui::Context) {
        self.finish_following();
        if let ai_personas::neural::live::RunnerObservation::Observed {
            session,
            finish_requested_by: None,
            ..
        } = &self.runner_observation
        {
            if !self.busy {
                let session = session.id.clone();
                self.command(ctx, Command::FinishRun { session });
            }
        }
    }

    pub(super) fn request_cancel_active_run_for_switch(&mut self, ctx: &egui::Context) {
        let already_global_paused = self.records("controls").iter().any(|c| {
            c["state"] != "running" && matches!(s(c, "scope"), "global")
        });
        if !already_global_paused {
            self.restore_global_after_colab_switch = true;
        }
        self.finish_following();
        let external_session = if self.following.is_none() {
            match &self.runner_observation {
                ai_personas::neural::live::RunnerObservation::Observed {
                    session,
                    finish_requested_by: None,
                    ..
                } => Some(session.id.clone()),
                _ => None,
            }
        } else {
            None
        };
        let operator = self.operator.trim().to_owned();
        if operator.is_empty() {
            return;
        }
        let (root, tx, ctx) = (self.root.clone(), self.tx.clone(), ctx.clone());
        self.busy = true;
        self.error = None;
        std::thread::spawn(move || {
            if let Some(session) = external_session {
                let _ = operator_call(&root, &operator, Command::FinishRun { session }, None);
            }
            let result = operator_call(
                &root,
                &operator,
                Command::Control {
                    scope: "global".to_owned(),
                    state: "paused".to_owned(),
                    reason: "Cancelled in-flight turns to switch Google Colab immediately"
                        .to_owned(),
                },
                None,
            );
            let _ = tx.send(Update::Done {
                result,
                start_workspace: false,
            });
            ctx.request_repaint();
        });
    }

    pub(super) fn restore_global_scheduling_async(&mut self, ctx: &egui::Context) {
        self.restore_global_after_colab_switch = false;
        let operator = self.operator.trim().to_owned();
        if operator.is_empty() {
            return;
        }
        let (root, tx, ctx) = (self.root.clone(), self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let _ = operator_call(
                &root,
                &operator,
                Command::Control {
                    scope: "global".to_owned(),
                    state: "running".to_owned(),
                    reason: "Restored global scheduling after cancelling immediate Google Colab switch"
                        .to_owned(),
                },
                None,
            );
            let _ = tx.send(Update::ColabModelSynced {
                changed: true,
                ready_notice: None,
            });
            ctx.request_repaint();
        });
    }

    fn settings_dialog(&mut self, ctx: &egui::Context) {
        let Some(Dialog::Settings(mut form)) = self.dialog.take() else {
            self.dialog_scroll_identity = None;
            return;
        };
        let (keep_open, command, start_workspace) = form.show_modal(ctx, self);
        if keep_open {
            self.dialog = Some(Dialog::Settings(form));
            if let Some(command) = command {
                self.submitting_dialog = true;
                self.dispatch(ctx, command, None, start_workspace);
            }
        } else {
            if self.restore_global_after_colab_switch {
                self.restore_global_scheduling_async(ctx);
            }
            self.dialog_scroll_identity = None;
            self.save_layout();
        }
    }

    fn remember_observed_colab_boot(
        &mut self,
        live: &ai_personas::colab_cli::ManagedColabState,
    ) {
        let live_model = live.model_id.trim();
        let should_update = match self.last_synced_colab_started_unix {
            None => true,
            Some(prev) => {
                live.started_unix > prev
                    || (live.started_unix == prev
                        && (self.last_synced_colab_endpoint_id != live.colab_endpoint_id
                            || self
                                .last_synced_colab_model_id
                                .as_deref()
                                .is_none_or(|m| !m.eq_ignore_ascii_case(live_model))))
            }
        };
        if should_update {
            self.last_synced_colab_started_unix = Some(live.started_unix);
            self.last_synced_colab_endpoint_id = live.colab_endpoint_id.clone();
            self.last_synced_colab_model_id =
                (!live_model.is_empty()).then(|| live_model.to_owned());
        }
    }

    fn poll_colab_boot_and_sync(&mut self, ctx: &egui::Context) {
        let in_flight = ai_personas::colab_cli::in_flight_colab_boot_status();
        if in_flight.is_some() {
            if !self.colab_boot_was_in_flight {
                if let Some(prev_live) = ai_personas::colab_cli::load_live_colab_state()
                    .filter(|s| s.status.eq_ignore_ascii_case("running"))
                {
                    self.remember_observed_colab_boot(&prev_live);
                    if self.colab_launch_prior_started_unix.is_none() {
                        self.colab_launch_prior_started_unix = Some(prev_live.started_unix);
                    }
                }
            }
            self.colab_boot_was_in_flight = true;
            self.colab_launch_dispatched_at = None;
            return;
        }
        let boot_just_finished = std::mem::take(&mut self.colab_boot_was_in_flight);
        if self.snapshot.status.is_null() || self.colab_sync_in_flight {
            return;
        }
        if !self.has_colab_persona && !boot_just_finished {
            return;
        }
        let awaiting_launch_register = self
            .colab_launch_dispatched_at
            .is_some_and(|t| t.elapsed() < Duration::from_secs(5));
        let due = boot_just_finished
            || awaiting_launch_register
            || self
                .colab_sync_last_checked
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(3));
        if !due {
            return;
        }
        let Some(live) = ai_personas::colab_cli::load_live_colab_state() else {
            self.colab_sync_last_checked = Some(Instant::now());
            return;
        };
        if awaiting_launch_register
            && !boot_just_finished
            && self.colab_launch_prior_started_unix == Some(live.started_unix)
        {
            return;
        }
        let prior_started_unix = match (
            self.last_synced_colab_started_unix,
            self.colab_launch_prior_started_unix,
        ) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        self.colab_launch_dispatched_at = None;
        self.colab_launch_prior_started_unix = None;
        self.colab_sync_last_checked = Some(Instant::now());
        if !live.status.eq_ignore_ascii_case("running") {
            return;
        }
        let live_model = live.model_id.trim();
        if live_model.is_empty() {
            return;
        }
        let endpoint_changed = match (
            self.last_synced_colab_endpoint_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            live.colab_endpoint_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
        ) {
            (Some(prev_ep), Some(cur_ep)) => prev_ep != cur_ep,
            _ => false,
        };
        let model_changed = self
            .last_synced_colab_model_id
            .as_deref()
            .is_some_and(|m| !m.eq_ignore_ascii_case(live_model));
        let is_newer_boot = match prior_started_unix {
            None => true,
            Some(prev_unix) => {
                live.started_unix > prev_unix
                    || (live.started_unix == prev_unix && (endpoint_changed || model_changed))
            }
        };
        // Never re-sync personas back to an unchanged pre-switch VM when an upgrade
        // attempt failed or timed out under make-before-break.
        if !is_newer_boot {
            return;
        }
        let live_hw = live.accelerator.short_label(live.high_mem);
        let short_model = colab_short_model_label(live_model, live.hf_file.as_deref());
        let fallback_from = live
            .requested_accelerator
            .filter(|&ra| {
                ra != live.accelerator
                    || (ra.supports_high_mem()
                        && live.requested_high_mem.unwrap_or(live.high_mem) != live.high_mem)
            })
            .map(|ra| ra.short_label(live.requested_high_mem.unwrap_or(false)));
        let ready_notice = if boot_just_finished
            || self.notice.starts_with("Starting Google Colab")
            || self.notice.starts_with("Switching Google Colab")
        {
            Some(match fallback_from {
                Some(req_hw) => format!(
                    "Google Colab connected ({live_hw} · {short_model}, fell back from {req_hw}) — ready."
                ),
                None => format!("Google Colab connected ({live_hw} · {short_model}) — ready."),
            })
        } else {
            None
        };
        let requested_model = live
            .requested_model_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let is_fallback = fallback_from.is_some()
            || requested_model.is_some_and(|rm| !rm.eq_ignore_ascii_case(live_model))
            || live
                .fallback_note
                .as_deref()
                .is_some_and(|n| !n.trim().is_empty());

        let stale_personas: Vec<String> = self
            .records("personas")
            .iter()
            .filter_map(|p| {
                let body = &p["body"];
                if body["lifecycle"] == "retired" {
                    return None;
                }
                let mode = serde_json::from_value::<ai_personas::provider::AccessMode>(
                    body["provider"]["mode"].clone(),
                )
                .ok()?;
                if mode != ai_personas::provider::AccessMode::ColabCli {
                    return None;
                }
                let ep = s(&body["provider"], "endpoint_url");
                if !ep.is_empty()
                    && !ai_personas::colab_cli::endpoint_matches_managed(&live, ep)
                {
                    return None;
                }
                let stored_model = s(&body["provider"], "model").trim();
                if stored_model.eq_ignore_ascii_case(live_model) {
                    return None;
                }
                let should_sync = boot_just_finished
                    || is_fallback
                    || requested_model
                        .is_some_and(|rm| rm.eq_ignore_ascii_case(stored_model));
                if !should_sync {
                    return None;
                }
                let id = s(body, "id").trim();
                (!id.is_empty()).then(|| id.to_owned())
            })
            .collect();

        let sync_key = (
            live.started_unix,
            live.endpoint_base.clone(),
            live_model.to_owned(),
        );
        let needs_model_sync = !stale_personas.is_empty()
            && self.last_synced_colab_session.as_ref() != Some(&sync_key);

        if !needs_model_sync {
            self.remember_observed_colab_boot(&live);
            if let Some(msg) = ready_notice {
                if self.notice.starts_with("Starting Google Colab")
                    || self.notice.starts_with("Switching Google Colab")
                {
                    self.notice = msg;
                }
            }
            return;
        }
        let operator = self.operator.trim().to_owned();
        if operator.is_empty() {
            return;
        }
        self.remember_observed_colab_boot(&live);
        self.last_synced_colab_session = Some(sync_key);
        self.colab_sync_in_flight = true;
        let can_try_connect = !self.running && !self.runner_observed() && !self.busy;
        let strict_accelerator = !self.snapshot.status["config"]["colab_cli"]
            ["allow_low_tier_fallback"]
            .as_bool()
            .unwrap_or(false);
        let (root, tx, ctx) = (self.root.clone(), self.tx.clone(), ctx.clone());
        let live_clone = live.clone();
        std::thread::spawn(move || {
            let mut changed = false;
            let mut synced_via_connect = false;
            if can_try_connect {
                let (gpu, tpu) = match live_clone.accelerator.cli_flag_pair() {
                    Some(("--gpu", v)) => (Some(v.to_owned()), None),
                    Some(("--tpu", v)) => (None, Some(v.to_owned())),
                    _ => (Some("cpu".to_owned()), None),
                };
                let hf_repo = (!live_clone.hf_repo.trim().is_empty())
                    .then(|| live_clone.hf_repo.trim().to_owned());
                let hf_file = live_clone
                    .hf_file
                    .as_deref()
                    .map(str::trim)
                    .filter(|f| !f.is_empty())
                    .map(ToOwned::to_owned);
                let connect_cmd = Command::ConnectColab {
                    endpoint: Some(live_clone.endpoint_base.clone()),
                    model: Some(live_clone.model_id.trim().to_owned()),
                    gpu,
                    tpu,
                    high_mem: live_clone.high_mem,
                    engine: Some(live_clone.engine.as_str().to_owned()),
                    auth_mode: Some(live_clone.auth_mode.cli_value().to_owned()),
                    session: Some(live_clone.colab_session_name.clone()),
                    colab_bin: (!live_clone.colab_binary.trim().is_empty())
                        .then(|| live_clone.colab_binary.clone()),
                    hf_repo,
                    hf_file,
                    auto_start: false,
                    auto_stop_on_exit: Some(live_clone.auto_stop_on_exit),
                    strict_accelerator,
                };
                if operator_call(&root, &operator, connect_cmd, None).is_ok() {
                    synced_via_connect = true;
                    changed = true;
                }
            }
            if !synced_via_connect {
                let reason = format!(
                    "Synced active Google Colab model ({}) after runtime fallback/startup",
                    live_clone.accelerator.short_label(live_clone.high_mem)
                );
                for persona in stale_personas {
                    let cfg_cmd = Command::Configure {
                        persona,
                        model: Some(live_clone.model_id.trim().to_owned()),
                        effort: None,
                        expected: None,
                        reason: reason.clone(),
                    };
                    if operator_call(&root, &operator, cfg_cmd, None).is_ok() {
                        changed = true;
                    }
                }
            }
            let _ = tx.send(Update::ColabModelSynced {
                changed,
                ready_notice,
            });
            ctx.request_repaint();
        });
    }

    fn command(&mut self, ctx: &egui::Context, command: Command) {
        self.command_with_request(ctx, command, None);
    }
    fn command_with_request(&mut self, ctx: &egui::Context, command: Command, request: Option<String>) {
        self.dispatch(ctx, command, request, false);
    }
    fn dispatch(&mut self, ctx: &egui::Context, command: Command, request: Option<String>, start_workspace: bool) {
        let operator = self.operator.trim().to_owned();
        let run = matches!(command, Command::Run { .. });
        let bench = matches!(&command,Command::InstallCommand{..}|Command::RunCommand{..}|Command::CommandHistory(_));
        let role = matches!(&command, Command::TaskRole { .. });
        let is_connect_colab = matches!(&command, Command::ConnectColab { .. });
        if is_connect_colab {
            if let Some(prev_live) = ai_personas::colab_cli::load_live_colab_state()
                .filter(|s| s.status.eq_ignore_ascii_case("running"))
            {
                self.remember_observed_colab_boot(&prev_live);
            }
        }
        let start_workspace = match &command {
            Command::Message { work, persona, .. } => {
                if persona.is_empty() || persona == "*" {
                    self.paused_controls_for_target(work, None).is_empty()
                        && self.stage.model.work(work).is_none_or(|w| {
                            w.members.is_empty()
                                || w.members.iter().any(|m| {
                                    self.paused_controls_for_target(work, Some(m)).is_empty()
                                })
                        })
                } else {
                    self.paused_controls_for_target(work, Some(persona.as_str()))
                        .is_empty()
                }
            }
            _ => start_workspace,
        };
        let restore_global_after_colab = if is_connect_colab {
            std::mem::take(&mut self.restore_global_after_colab_switch)
        } else {
            false
        };
        if self.submitting_dialog {
            self.submitting_dialog_variant = self.dialog.as_ref().map(std::mem::discriminant);
        }
        let connection_override = if matches!(
            &command,
            Command::ConnectCodex(_)
                | Command::ConnectPlatform { .. }
                | Command::ConnectOpenRouter { .. }
                | Command::ConnectAnthropic { .. }
                | Command::ConnectGemini { .. }
                | Command::ConnectRemote { .. }
        ) {
            self.pending_connection_override.take()
        } else {
            self.pending_connection_override = None;
            None
        };
        if run {
            self.notice.clear();
            self.running = true
        } else {
            self.busy = true
        }
        self.error = None;
        let (root, tx, ctx) = (self.root.clone(), self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let mut result = if let Some(overrides) = connection_override {
                (|| -> Result<Value, String> {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|e| e.to_string())?;
                    if let Command::ConnectCodex(ref route) = command {
                        let probe_model = overrides.model.as_deref().unwrap_or("gpt-5.4");
                        let probe_effort = overrides.effort.as_deref().unwrap_or("high");
                        ai_personas::auth::configure_codex(
                            &route.codex_executable,
                            &route.host_home,
                            &route.codex_home,
                            probe_model,
                            probe_effort,
                        )
                        .map_err(|e| e.to_string())?;
                    }
                    let model_override = cli::ConnectionModelOverride {
                        personas: overrides.personas,
                        model: overrides.model.clone(),
                        effort: overrides.effort.clone(),
                        reason: overrides.reason,
                    };
                    let mut value = runtime
                        .block_on(cli::execute_connection_with_overrides(
                            &root,
                            &operator,
                            command,
                            request.as_deref(),
                            Some(&model_override),
                        ))
                        .map_err(|e| e.to_string())?;
                    value["models_updated"] = serde_json::json!({
                        "model": overrides.model,
                        "effort": overrides.effort,
                    });
                    Ok(value)
                })()
            } else {
                operator_call(&root, &operator, command, request.as_deref())
            };
            if is_connect_colab {
                if restore_global_after_colab {
                    let _ = operator_call(
                        &root,
                        &operator,
                        Command::Control {
                            scope: "global".to_owned(),
                            state: "running".to_owned(),
                            reason: "Restored global scheduling after immediate Google Colab switch"
                                .to_owned(),
                        },
                        None,
                    );
                }
                if let Ok(ref mut value) = result {
                    let mut auto_resumed: u64 = 0;
                    if start_workspace {
                        let (global_paused, runtime_paused) =
                            query_runtime_paused_persona_scopes(&root);
                        if !global_paused {
                            for scope in runtime_paused {
                                if operator_call(
                                    &root,
                                    &operator,
                                    Command::Control {
                                        scope,
                                        state: "running".to_owned(),
                                        reason: "Auto-resumed persona after switching Google Colab runtime/model"
                                            .to_owned(),
                                    },
                                    None,
                                )
                                .is_ok()
                                {
                                    auto_resumed += 1;
                                }
                            }
                        }
                    }
                    value["auto_resumed_personas"] = serde_json::json!(auto_resumed);
                    value["scheduling_controls"] =
                        serde_json::json!(query_paused_controls_json(&root));
                }
            }
            let _ = tx.send(if run {
                Update::RunDone(result)
            } else if bench {
                Update::BenchDone(result)
            } else if let Some(key) = request.filter(|_| role) {
                Update::RoleDone(key, result)
            } else {
                Update::Done { result, start_workspace }
            });
            ctx.request_repaint();
        });
    }
    fn dispatch_resume_batch(
        &mut self,
        ctx: &egui::Context,
        commands: Vec<Command>,
        start_workspace: bool,
    ) {
        let operator = self.operator.trim().to_owned();
        if self.submitting_dialog {
            self.submitting_dialog_variant = self.dialog.as_ref().map(std::mem::discriminant);
        }
        self.busy = true;
        self.error = None;
        let work = commands
            .first()
            .and_then(|c| match c {
                Command::Resume { work, .. } | Command::ResumeAll { work, .. } => {
                    Some(work.clone())
                }
                _ => None,
            })
            .unwrap_or_default();
        let (root, tx, ctx) = (self.root.clone(), self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let mut decision_requests = Vec::with_capacity(commands.len());
            let mut result: Result<Value, String> = Ok(Value::Null);
            for cmd in commands {
                match operator_call(&root, &operator, cmd, None) {
                    Ok(v) => decision_requests.push(v),
                    Err(e) => {
                        result = Err(e);
                        break;
                    }
                }
            }
            if result.is_ok() {
                result = Ok(serde_json::json!({
                    "work": work,
                    "decision_requests": decision_requests,
                }));
            }
            let _ = tx.send(Update::Done {
                result,
                start_workspace,
            });
            ctx.request_repaint();
        });
    }
    pub(in crate::desktop::neural) fn open_delivery_reader(
        &mut self,
        ctx: &egui::Context,
        reference: &str,
        artifact: Option<&str>,
    ) {
        let model = self.stage.model.clone();
        if let Some(d) = model.deliveries.iter().find(|d| d.reference == reference) {
            if self.tool.is_some() {
                self.close_tool_sheet(ctx);
            }
            self.stage.palette.open = false;
            self.set_focus(Focus::Delivery(reference.to_owned()));
            self.delivery_reader.open(d, artifact, ctx);
            ctx.request_repaint();
        } else {
            self.delivery_reader.close();
            self.open_issued_package(ctx, reference);
        }
    }
    fn open_resource(&mut self, ctx: &egui::Context, reference: String) {
        self.delivery_reader.close();
        if reference.starts_with("delivery:") {
            self.open_issued_package(ctx, &reference);
        } else {
            self.open_named_resource(ctx, reference, None);
        }
    }
    fn open_named_resource(&mut self, ctx: &egui::Context, reference: String, output: Option<(String,String)>) {
        self.delivery_reader.close();
        self.print_preview = None;
        self.delivery_desk.record_origin(self.tool == Some(Tool::Delivery), &self.layout.delivery, &self.work, &reference);
        self.preview_package = output.as_ref().filter(|(source, _)| reference.starts_with("asset:")
            && (source.starts_with("delivery:") || source.starts_with("human_request:"))).map(|(source, _)| source.clone());
        if let Some(asset) = self.snapshot.assets.iter().find(|a| a["reference"] == reference) {
            self.artifact_folders.directory = ai_personas::library_folders::split(s(&asset["body"], "path")).0.to_owned();
        }
        self.selected_reference = reference.clone();
        self.reference_input = reference.clone();
        if !self.snapshot.hydration.is_complete() {
            self.prioritize_backfill(data::BackfillPriority::Assets);
        }
        self.tool = Some(Tool::Artifacts);
        self.artifact_mode = ArtifactView::Retained;
        self.preview_generation += 1;
        self.preview_member = None;
        self.preview_pending = true;
        self.preview_metadata = Value::Null;
        self.viewer.clear_selection();
        self.error = None;
        let (root, serial, tx, ctx) = (
            self.root.clone(),
            self.preview_generation,
            self.tx.clone(),
            ctx.clone(),
        );
        std::thread::spawn(move || {
            let result = data::preview_output(&root, &reference, output.as_ref()).map_err(|e| e.to_string());
            let _ = tx.send(Update::Preview(serial, result));
            ctx.request_repaint();
        });
    }
    fn apply_snapshot_state(&mut self, mut snapshot: data::Snapshot) {
        self.cursor = self.cursor.max(snapshot.cursor);
        if snapshot.is_backfill_only {
            self.snapshot.hydration = std::mem::take(&mut snapshot.hydration);
            self.snapshot.cursor = self.snapshot.cursor.max(snapshot.cursor);
            self.defer_drop(snapshot);
        } else {
            let prev = std::mem::replace(&mut self.snapshot, snapshot);
            self.snapshot_generation = next_snapshot_generation();
            self.has_colab_persona = self.records("personas").iter().any(|p| {
                serde_json::from_value::<ai_personas::provider::AccessMode>(
                    p["body"]["provider"]["mode"].clone(),
                )
                .ok()
                    == Some(ai_personas::provider::AccessMode::ColabCli)
            });
            self.defer_drop(prev);
        }
    }

    fn flush_snapshot_batches(
        &mut self,
        pending_older_events: &mut Vec<Vec<Value>>,
        pending_newer_events: &mut Vec<Vec<Value>>,
        pending_decisions: &mut Vec<Vec<Value>>,
        pending_total_events: &mut usize,
    ) {
        let prepend_len: usize = pending_older_events.iter().map(Vec::len).sum();
        let append_len: usize = pending_newer_events.iter().map(Vec::len).sum();
        let total_hint = std::mem::take(pending_total_events);
        const MAX_APP_EVENTS_KEEP: usize = 600;
        const MAX_APP_EVENTS_EVICT_THRESHOLD: usize = 750;
        if prepend_len > 0 || append_len > 0 {
            if prepend_len > 0 {
                let mut older_chunks = std::mem::take(pending_older_events);
                let mut newer_chunks = std::mem::take(pending_newer_events);
                let newer_total = self.events.len() + append_len;
                if newer_total >= MAX_APP_EVENTS_KEEP {
                    self.defer_drop(older_chunks);
                    if append_len > 0 {
                        let target_cap = total_hint
                            .max(newer_total)
                            .min(MAX_APP_EVENTS_EVICT_THRESHOLD);
                        if target_cap > self.events.capacity() {
                            self.events
                                .reserve(target_cap.saturating_sub(self.events.len()));
                        }
                        for mut chunk in newer_chunks {
                            self.events.append(&mut chunk);
                        }
                    }
                } else {
                    let needed_len = self.events.len() + prepend_len + append_len;
                    let target_cap = total_hint
                        .max(needed_len)
                        .min(MAX_APP_EVENTS_EVICT_THRESHOLD);
                    if self.events.is_empty()
                        && older_chunks.len() == 1
                        && newer_chunks.is_empty()
                    {
                        self.events = older_chunks.pop().unwrap();
                        if target_cap > self.events.capacity() {
                            self.events
                                .reserve(target_cap.saturating_sub(self.events.len()));
                        }
                    } else {
                        let mut merged = Vec::with_capacity(target_cap);
                        for mut chunk in older_chunks.into_iter().rev() {
                            merged.append(&mut chunk);
                        }
                        merged.append(&mut self.events);
                        for mut chunk in newer_chunks.drain(..) {
                            merged.append(&mut chunk);
                        }
                        let prev_buf = std::mem::replace(&mut self.events, merged);
                        if prev_buf.capacity() > 0 {
                            self.defer_drop(prev_buf);
                        }
                    }
                }
            } else if append_len > 0 {
                let needed_len = self.events.len() + append_len;
                let target_cap = total_hint
                    .max(needed_len)
                    .min(MAX_APP_EVENTS_EVICT_THRESHOLD);
                let mut chunks = std::mem::take(pending_newer_events);
                if self.events.is_empty() && chunks.len() == 1 {
                    self.events = chunks.pop().unwrap();
                } else {
                    if target_cap > self.events.capacity() {
                        self.events
                            .reserve(target_cap.saturating_sub(self.events.len()));
                    }
                    for mut chunk in chunks {
                        self.events.append(&mut chunk);
                    }
                }
            }
            if self.events.len() > MAX_APP_EVENTS_EVICT_THRESHOLD {
                let excess = self.events.len() - MAX_APP_EVENTS_KEEP;
                let evicted: Vec<Value> = self.events.drain(..excess).collect();
                self.defer_drop(evicted);
                if self.events.capacity() > MAX_APP_EVENTS_EVICT_THRESHOLD * 2 {
                    self.events.shrink_to(MAX_APP_EVENTS_EVICT_THRESHOLD);
                }
            }
        }
        if !pending_decisions.is_empty() {
            const MAX_APP_DECISIONS_KEEP: usize = 256;
            const MAX_APP_DECISIONS_EVICT_THRESHOLD: usize = 320;
            fn decision_sort_key(d: &Value) -> (i64, i64) {
                (
                    d["accepted"].as_i64().unwrap_or(0),
                    d["order"].as_i64().unwrap_or(0),
                )
            }
            let chunks = std::mem::take(pending_decisions);
            let total_new: usize = chunks.iter().map(Vec::len).sum();
            if total_new > 0 {
                let mut incoming = if chunks.len() == 1 {
                    chunks.into_iter().next().unwrap()
                } else {
                    let mut buf = Vec::with_capacity(total_new);
                    for mut chunk in chunks.into_iter().rev() {
                        buf.append(&mut chunk);
                    }
                    buf
                };
                let incoming_sorted = incoming
                    .windows(2)
                    .all(|w| decision_sort_key(&w[0]) <= decision_sort_key(&w[1]));
                if !incoming_sorted {
                    incoming.sort_by_key(decision_sort_key);
                }
                let mut decisions_mutated = false;
                if self.character_decisions.is_empty() {
                    self.character_decisions = incoming;
                    decisions_mutated = true;
                } else {
                    let existing_first = decision_sort_key(&self.character_decisions[0]);
                    let existing_last = decision_sort_key(
                        self.character_decisions
                            .last()
                            .expect("character_decisions is non-empty"),
                    );
                    let incoming_first = decision_sort_key(&incoming[0]);
                    let incoming_last = decision_sort_key(
                        incoming.last().expect("incoming decisions is non-empty"),
                    );
                    if incoming_first >= existing_last {
                        self.character_decisions.append(&mut incoming);
                        decisions_mutated = true;
                    } else if incoming_last <= existing_first {
                        if self.character_decisions.len() >= MAX_APP_DECISIONS_KEEP {
                            self.defer_drop(incoming);
                        } else {
                            let mut merged = Vec::with_capacity(
                                incoming.len() + self.character_decisions.len(),
                            );
                            merged.append(&mut incoming);
                            merged.append(&mut self.character_decisions);
                            let prev = std::mem::replace(&mut self.character_decisions, merged);
                            if prev.capacity() > 0 {
                                self.defer_drop(prev);
                            }
                            decisions_mutated = true;
                        }
                    } else {
                        let mut merged = Vec::with_capacity(
                            incoming.len() + self.character_decisions.len(),
                        );
                        let mut existing_it = std::mem::take(&mut self.character_decisions)
                            .into_iter()
                            .peekable();
                        let mut incoming_it = incoming.into_iter().peekable();
                        loop {
                            let take_existing = match (existing_it.peek(), incoming_it.peek()) {
                                (Some(a), Some(b)) => decision_sort_key(a) <= decision_sort_key(b),
                                (Some(_), None) => {
                                    merged.extend(existing_it);
                                    break;
                                }
                                (None, Some(_)) => {
                                    merged.extend(incoming_it);
                                    break;
                                }
                                (None, None) => break,
                            };
                            if take_existing {
                                merged.push(existing_it.next().unwrap());
                            } else {
                                merged.push(incoming_it.next().unwrap());
                            }
                        }
                        self.character_decisions = merged;
                        decisions_mutated = true;
                    }
                }
                if self.character_decisions.len() > MAX_APP_DECISIONS_EVICT_THRESHOLD {
                    let excess = self.character_decisions.len() - MAX_APP_DECISIONS_KEEP;
                    let evicted: Vec<Value> = self.character_decisions.drain(..excess).collect();
                    self.defer_drop(evicted);
                    if self.character_decisions.capacity() > MAX_APP_DECISIONS_EVICT_THRESHOLD * 2 {
                        self.character_decisions
                            .shrink_to(MAX_APP_DECISIONS_EVICT_THRESHOLD);
                    }
                    decisions_mutated = true;
                }
                if decisions_mutated {
                    self.decisions_generation = next_decisions_generation();
                }
            }
        }
    }

    fn finalize_snapshot_selection(&mut self) {
        if self.work.is_empty() {
            self.work = (self.tool == Some(Tool::Delivery))
                .then(|| self.selected_home_package())
                .flatten()
                .and_then(|d| d["body"]["work"].as_str().map(str::to_owned))
                .or_else(|| self.home_index.activities.first().map(|a| a.id.clone()))
                .unwrap_or_default();
        }
        if self.persona.is_empty() {
            self.persona = self
                .records("participation")
                .iter()
                .find(|r| r["body"]["work"] == self.work)
                .map(|r| s(&r["body"], "persona").into())
                .or_else(|| {
                    self.records("personas")
                        .first()
                        .map(|r| s(&r["body"], "id").into())
                })
                .unwrap_or_default();
        }
        if self.tool == Some(Tool::Profile) {
            self.align_profile_activity();
        }
    }

    fn align_focus_selection(&mut self) {
        if self.focus == Focus::None || self.tool.is_some() {
            return;
        }
        let focus = self.focus.clone();
        let model = self.stage.model.clone();
        if let Some(work) = focus
            .work(&model)
            .filter(|&w| !w.is_empty() && w != self.work.as_str() && model.work(w).is_some())
        {
            self.select_activity(work);
        }
        match &focus {
            Focus::None | Focus::Work(_) => {}
            Focus::Persona(id) => {
                if model.persona(id).is_some() {
                    self.persona = id.clone();
                }
            }
            Focus::Outcome(r) => {
                if let Some(owner) = model
                    .outcome(r)
                    .map(|o| o.owner.as_str())
                    .filter(|&owner| !owner.is_empty() && model.persona(owner).is_some())
                {
                    self.persona = owner.to_owned();
                }
            }
            Focus::Delivery(r) => {
                if let Some(d) = model.delivery(r) {
                    self.layout.delivery = r.clone();
                    if !d.owner.is_empty() && model.persona(&d.owner).is_some() {
                        self.persona = d.owner.clone();
                    }
                }
            }
            Focus::Event(seq) => {
                if let Some(e) = model
                    .entry(*seq)
                    .filter(|e| model.persona(&e.actor).is_some())
                {
                    self.persona = e.actor.clone();
                }
            }
            Focus::Request(r) => {
                if let Some(need) = model.need(r) {
                    if let Some(id) = r
                        .strip_prefix("human_request:")
                        .and_then(|rest| rest.rsplit_once('@'))
                        .map(|(id, _)| id)
                    {
                        self.select_human_request(id);
                    }
                    if let Some(work) = need
                        .work
                        .as_deref()
                        .filter(|&w| !w.is_empty() && w != self.work.as_str() && model.work(w).is_some())
                    {
                        self.select_activity(work);
                    }
                    if let Some(persona) = need
                        .persona
                        .as_deref()
                        .filter(|&p| !p.is_empty() && model.persona(p).is_some())
                    {
                        self.persona = persona.to_owned();
                    }
                }
            }
        }
    }

    fn drain(&mut self, ctx: &egui::Context) {
        self.delivery_reader.drain();
        #[derive(Default)]
        struct PendingStatus {
            runner: Option<ai_personas::neural::live::RunnerObservation>,
            stage: Option<Arc<stage::StageModel>>,
            home_index: Option<Arc<home_index::Index>>,
            streams: Option<BTreeMap<String, ai_personas::neural::live::Progress>>,
            error: Option<String>,
            older_events: Vec<Vec<Value>>,
            newer_events: Vec<Vec<Value>>,
            decisions: Vec<Vec<Value>>,
            total_events: usize,
            any_snapshot_applied: bool,
        }

        let cursor_before = self.cursor;
        let records_gen_before = self.stage.model.records_generation;
        let mut pending = PendingStatus::default();
        let mut nudge_workers = false;

        let flush_status = |app: &mut Self, pending: &mut PendingStatus| {
            app.flush_snapshot_batches(
                &mut pending.older_events,
                &mut pending.newer_events,
                &mut pending.decisions,
                &mut pending.total_events,
            );
            if let Some(idx) = pending.home_index.take() {
                let prev = std::mem::replace(&mut app.home_index, idx);
                app.defer_drop(prev);
            }
            if let Some(model) = pending.stage.take() {
                let prev = std::mem::replace(&mut app.stage.model, model);
                app.defer_drop(prev);
            }
            if let Some(e) = pending.error.take() {
                app.runner_observation =
                    ai_personas::neural::live::RunnerObservation::Unavailable {
                        reason: e.clone(),
                    };
                app.snapshot_generation = next_snapshot_generation();
                for call in &mut app.snapshot.active {
                    if let Some(fields) = call.as_object_mut() {
                        fields.remove("reply_draft");
                        fields.remove("live_preview");
                        fields.remove("live_reasoning");
                        fields.remove("live_peer_target");
                        fields.remove("live_peer_text");
                        fields.remove("live_kind");
                    }
                }
                app.error = Some(e);
                pending.runner = None;
                pending.streams = None;
            } else {
                if let Some(runner) = pending.runner.take() {
                    let now_external_observed = matches!(
                        &runner,
                        ai_personas::neural::live::RunnerObservation::Observed { session, .. }
                            if session.process_id != std::process::id()
                    );
                    if app.was_external_runner_observed
                        && matches!(
                            runner,
                            ai_personas::neural::live::RunnerObservation::Unobserved
                        )
                    {
                        if !app.fabric.probing {
                            app.was_external_runner_observed = false;
                            app.fabric.refresh_async();
                        }
                    } else if now_external_observed {
                        app.was_external_runner_observed = true;
                    } else if matches!(
                        runner,
                        ai_personas::neural::live::RunnerObservation::Observed { .. }
                    ) {
                        app.was_external_runner_observed = false;
                    }
                    app.runner_observation = runner;
                    app.snapshot_generation = next_snapshot_generation();
                }
                if let Some(streams) = pending.streams.take() {
                    for call in &mut app.snapshot.active {
                        if let Some(fields) = call.as_object_mut() {
                            fields.remove("reply_draft");
                            fields.remove("live_preview");
                            fields.remove("live_reasoning");
                            fields.remove("live_peer_target");
                            fields.remove("live_peer_text");
                            fields.remove("live_kind");
                        }
                        if let Some(progress) = streams.get(s(call, "id")) {
                            call["stream_bytes"] = serde_json::json!(progress.stream_bytes);
                            call["observed_at"] = serde_json::json!(progress.observed_at);
                            if let Some(draft) = &progress.reply_draft {
                                call["reply_draft"] = serde_json::json!(draft);
                            }
                            if let Some(preview) = &progress.live_preview {
                                call["live_preview"] = serde_json::json!(preview);
                            }
                            if let Some(reasoning) = &progress.live_reasoning {
                                call["live_reasoning"] = serde_json::json!(reasoning);
                            }
                            if let Some(peer_target) = &progress.live_peer_target {
                                call["live_peer_target"] = serde_json::json!(peer_target);
                            }
                            if let Some(peer_text) = &progress.live_peer_text {
                                call["live_peer_text"] = serde_json::json!(peer_text);
                            }
                            if let Some(kind) = &progress.live_kind {
                                call["live_kind"] = serde_json::json!(kind);
                            }
                        }
                    }
                    // Preserve live `"workcell:*"` stream model & execution provenance onto cached
                    // `delegated_tasks` even on stream-only ticks without a DB snapshot.
                    for (key, progress) in &streams {
                        if !key.starts_with("workcell:") {
                            continue;
                        }
                        let wc_model = progress
                            .workcell_model
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let wc_model_name = progress
                            .workcell_model_name
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let wc_exec_surface = progress
                            .workcell_execution_surface
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let wc_exec_transport = progress
                            .workcell_execution_transport
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let wc_failover_reason = progress
                            .workcell_failover_reason
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if wc_model.is_none()
                            && wc_model_name.is_none()
                            && wc_exec_surface.is_none()
                            && wc_exec_transport.is_none()
                            && wc_failover_reason.is_none()
                        {
                            continue;
                        }
                        let tag_task_id = progress
                            .invocation_tag()
                            .and_then(|t| t.strip_prefix("workcell:"))
                            .and_then(|rest| rest.split(':').next())
                            .filter(|tid| !tid.is_empty());
                        let key_work_actor = key
                            .strip_prefix("workcell:")
                            .and_then(|rest| rest.rsplit_once(':'));
                        for task in &mut app.snapshot.delegated_tasks {
                            let matches_task = tag_task_id
                                .is_some_and(|tid| task.task_id == tid)
                                || (tag_task_id.is_none()
                                    && key_work_actor.is_some_and(|(w, a)| {
                                        task.work == w && task.actor == a && task.is_active()
                                    }));
                            if !matches_task {
                                continue;
                            }
                            let live_newer = progress.observed_at >= task.updated;
                            if let Some(m) = wc_model {
                                if task.effective_model.is_none() || live_newer {
                                    task.effective_model = Some(m.to_owned());
                                }
                            }
                            if let Some(name) = wc_model_name {
                                if task.effective_model_name.is_none() || live_newer {
                                    task.effective_model_name = Some(name.to_owned());
                                }
                            }
                            if let Some(es) = wc_exec_surface {
                                if task.execution_surface.is_none() || live_newer {
                                    task.execution_surface = Some(es.to_owned());
                                }
                            }
                            if let Some(et) = wc_exec_transport {
                                if task.execution_transport.is_none() || live_newer {
                                    task.execution_transport = Some(et.to_owned());
                                }
                            }
                            if let Some(fr) = wc_failover_reason {
                                if task.failover_reason.is_none() || live_newer {
                                    task.failover_reason = Some(fr.to_owned());
                                }
                            }
                        }
                    }
                }
            }
            if pending.any_snapshot_applied {
                pending.any_snapshot_applied = false;
                app.finalize_snapshot_selection();
                if app.cursor != cursor_before
                    || app.stage.model.records_generation != records_gen_before
                {
                    app.workcell_refresh_pending = true;
                }
            }
        };

        while let Ok(update) = self.rx.try_recv() {
            match update {
                Update::Status(result) => {
                    self.polling = false;
                    match result {
                        Ok(fresh) => {
                            let mut fresh = *fresh;
                            pending.error = None;
                            pending.runner = Some(fresh.runner);
                            if let Some(model) = fresh.stage.take() {
                                if let Some(prev) = pending.stage.replace(model) {
                                    self.defer_drop(prev);
                                }
                            }
                            if let Some(idx) = fresh.home_index.take() {
                                if let Some(prev) = pending.home_index.replace(idx) {
                                    self.defer_drop(prev);
                                }
                            }
                            if let Some(toolchain) = fresh.toolchain.take() {
                                self.toolchain = toolchain;
                            }
                            if let Some(mut snapshot) = fresh.snapshot.take() {
                                if !snapshot.is_backfill_only || !snapshot.events.is_empty() {
                                    nudge_workers = true;
                                }
                                pending.total_events =
                                    pending.total_events.max(snapshot.hydration.total_events);
                                if !snapshot.older_events.is_empty() {
                                    pending
                                        .older_events
                                        .push(std::mem::take(&mut snapshot.older_events));
                                }
                                let prev_cursor = self.cursor;
                                let has_live_workcell_wake = cursor_before > 0
                                    && prev_cursor > 0
                                    && !snapshot.is_backfill_only
                                    && snapshot.events.iter().any(|ev| {
                                        let seq = ev
                                            .get("event")
                                            .and_then(Value::as_i64)
                                            .or_else(|| ev.get("seq").and_then(Value::as_i64))
                                            .unwrap_or(0);
                                        seq > prev_cursor
                                            && matches!(
                                                ev.get("kind").and_then(Value::as_str),
                                                Some(
                                                    "delegated_consultation"
                                                        | "delegated_task_completed"
                                                )
                                            )
                                    });
                                if !snapshot.events.is_empty() {
                                    pending
                                        .newer_events
                                        .push(std::mem::take(&mut snapshot.events));
                                }
                                if !snapshot.character_decisions.is_empty() {
                                    pending
                                        .decisions
                                        .push(std::mem::take(&mut snapshot.character_decisions));
                                }
                                self.apply_snapshot_state(snapshot);
                                pending.any_snapshot_applied = true;
                                if has_live_workcell_wake {
                                    let global_paused = self.records("controls").iter().any(|c| {
                                        c["state"] != "running"
                                            && matches!(s(c, "scope"), "global" | "admission")
                                    });
                                    let pending_runner_blocks = matches!(
                                        pending.runner,
                                        Some(
                                            ai_personas::neural::live::RunnerObservation::Observed {
                                                ..
                                            } | ai_personas::neural::live::RunnerObservation::Unavailable {
                                                ..
                                            }
                                        )
                                    );
                                    if !self.closing
                                        && !global_paused
                                        && !self.running
                                        && self.following.is_none()
                                        && !self.runner_observed()
                                        && !pending_runner_blocks
                                        && !self.busy
                                    {
                                        self.spawn_follow(ctx, None);
                                        self.notice = "Delegated workcell event arrived — workspace runner started.".into();
                                    }
                                }
                            }
                            pending.streams = Some(fresh.streams);
                        }
                        Err(e) => {
                            pending.error = Some(e);
                            pending.runner = None;
                            pending.streams = None;
                        }
                    }
                }
                other => {
                    flush_status(self, &mut pending);
                    match other {
                        Update::Status(_) => unreachable!(),
                        Update::Preview(serial, result) if serial == self.preview_generation => {
                            self.preview_pending = false;
                            match result {
                                Ok(preview) => {
                                    match self.viewer.open_snapshot(
                                        preview.directory,
                                        preview.path,
                                        preview.digest,
                                        self.preview_member.take(),
                                    ) {
                                        Ok(()) => self.preview_metadata = preview.metadata,
                                        Err(error) => {
                                            self.preview_metadata = Value::Null;
                                            self.error = Some(error);
                                        }
                                    }
                                }
                                Err(e) => self.error = Some(e),
                            }
                        }
                        Update::Preview(_, _) => {}
                        Update::Saved(serial, result) => match result {
                            Ok(note) => {
                                if let Some(preview) = &mut self.print_preview {
                                    preview.finish_export(serial, Some(&note));
                                }
                                self.notice = note;
                                if self
                                    .export_dialog
                                    .as_ref()
                                    .is_some_and(|d| d.serial == serial)
                                {
                                    self.export_dialog = None;
                                }
                            }
                            Err(e) => {
                                if let Some(dialog) =
                                    self.export_dialog.as_mut().filter(|d| d.serial == serial)
                                {
                                    dialog.failed(e);
                                } else {
                                    self.error = Some(e);
                                }
                            }
                        },
                        Update::LiveMessage(result) => {
                            if self.live_composer.receive(result) {
                                self.mark_poll_stale();
                                let global_paused = self.records("controls").iter().any(|c| {
                                    c["state"] != "running"
                                        && matches!(s(c, "scope"), "global" | "admission")
                                });
                                if !self.closing
                                    && !global_paused
                                    && !self.running
                                    && !self.runner_observed()
                                {
                                    self.spawn_follow(ctx, None);
                                    self.notice = "Message sent — workspace runner started.".into();
                                }
                            }
                        }
                        Update::ColabModelSynced {
                            changed,
                            ready_notice,
                        } => {
                            self.colab_sync_in_flight = false;
                            if changed {
                                self.mark_poll_stale();
                                self.nudge_monitor();
                            }
                            if let Some(msg) = ready_notice {
                                if self.notice.starts_with("Starting Google Colab")
                                    || self.notice.starts_with("Switching Google Colab")
                                {
                                    self.notice = msg;
                                }
                            }
                        }
                        Update::BenchDone(result) => {
                            self.busy = false;
                            self.command_bench.receive(result);
                            self.mark_poll_stale();
                        }
                        Update::RoleDone(key, result) => self.role_returned(&key, result),
                        Update::Done {
                            result,
                            start_workspace,
                        } => {
                            self.busy = false;
                            if self.submitting_dialog {
                                let same_dialog = match (
                                    self.submitting_dialog_variant.take(),
                                    self.dialog.as_ref(),
                                ) {
                                    (Some(expected), Some(current)) => {
                                        std::mem::discriminant(current) == expected
                                    }
                                    (None, Some(_)) => true,
                                    _ => false,
                                };
                                let keep_project = matches!(self.dialog, Some(Dialog::Render(_)))
                                    && result
                                        .as_ref()
                                        .is_ok_and(|v| v["already_installed"].is_boolean());
                                if result.is_ok() && same_dialog && !keep_project {
                                    self.dialog = None;
                                }
                                self.submitting_dialog = false;
                            }
                            if let Ok(value) = &result {
                                if let Some(receipt) = value["operator_receipt"].as_str() {
                                    let target = value["mesh"]
                                        .as_str()
                                        .filter(|_| value["success"] == true)
                                        .unwrap_or(receipt);
                                    self.open_resource(ctx, target.into());
                                }
                            }
                            let succeeded = result.is_ok();
                            self.stage.finish_stage_request(succeeded);
                            let is_resume = result.as_ref().is_ok_and(|v| {
                                v["decision_requests"].is_array() || v["resumed"].is_string()
                            });
                            let is_colab_connect = result
                                .as_ref()
                                .is_ok_and(|v| v["workspace_connection"] == "colab_cli");
                            let paused_scopes = result
                                .as_ref()
                                .map(|v| self.paused_scopes_from_result(v))
                                .unwrap_or_default();
                            let global_paused = paused_scopes
                                .iter()
                                .any(|scope| matches!(scope.as_str(), "global" | "admission"));
                            self.command_finished(result);
                            let colab_still_booting = is_colab_connect
                                && (self.notice.starts_with("Starting Google Colab")
                                    || self.notice.starts_with("Switching Google Colab"));
                            if succeeded && !self.closing {
                                let notice_before = self.notice.clone();
                                if start_workspace {
                                    if global_paused || !paused_scopes.is_empty() {
                                        let hold = paused_scopes.join(", ");
                                        self.notice = if notice_before.is_empty() {
                                            format!(
                                                "Scheduling is held ({hold}), so the workspace runner was not started. Resume the held scope to lift it."
                                            )
                                        } else {
                                            format!(
                                                "{notice_before} - scheduling is held ({hold}), so the runner was not started. Resume the held scope to lift it."
                                            )
                                        };
                                    } else if !self.running && !self.runner_observed() {
                                        self.spawn_follow(ctx, None);
                                        if colab_still_booting {
                                            self.notice = notice_before;
                                        } else if !notice_before.is_empty() {
                                            self.notice = format!(
                                                "{notice_before} - workspace runner started."
                                            );
                                        } else {
                                            self.notice = "Workspace runner started.".into();
                                        }
                                    }
                                } else if is_resume && !paused_scopes.is_empty() {
                                    let hold = paused_scopes.join(", ");
                                    self.notice = if notice_before.is_empty() {
                                        format!("Scheduling is held ({hold}).")
                                    } else {
                                        format!(
                                            "{notice_before} - scheduling is held ({hold})."
                                        )
                                    };
                                }
                            }
                        }
                        Update::RunDone(result) => {
                            self.running = false;
                            let followed = self.following.take();
                            match result {
                                Ok(_) => {
                                    self.notice = match followed {
                                        Some((None, _)) => "Workspace run finished".into(),
                                        Some((Some(_), _)) => "Activity run finished".into(),
                                        None => "Run finished".into(),
                                    }
                                }
                                Err(error) => self.error = Some(error),
                            }
                            self.mark_poll_stale();
                        }
                    }
                }
            }
        }
        flush_status(self, &mut pending);
        if self.stage.model.records_generation != records_gen_before && self.focus != Focus::None {
            self.align_focus_selection();
        }
        if nudge_workers {
            if DeferredWorker::is_live(&self.delta_ledger_worker) {
                self.delta_ledger_worker.nudge();
            }
            if DeferredWorker::is_live(&self.flow_worker) {
                self.flow_worker.nudge();
            }
        }
    }
    fn command_finished(&mut self, result: Result<Value, String>) {
        match result {
            Ok(v) => {
                self.notice = if v["session"].is_string() && v["requested_by"].is_string() {
                    "Finish requested for this run".into()
                } else if let (Some(kind), Some(work)) = (v["kind"].as_str(), v["work"].as_str()) {
                    self.delivery_reader.close();
                    self.open_home_activity(work);
                    if let Some(invited) = v["invited"].as_array().and_then(|p|p.first()).and_then(Value::as_str) { self.persona = invited.into(); }
                    if kind == "social" { "Conversation opened".into() } else { "Task created".into() }
                } else if v["reference"].as_str().is_some_and(|r| r.starts_with("agreement:") || r.starts_with("agreement_position:")) {
                    let position = v["agreement"].as_str();
                    let edition = position.or(v["reference"].as_str());
                    if self.tool == Some(Tool::Agreements) && v["work"] == self.work {
                        self.show_agreements(edition.map(str::to_owned));
                        self.agreement_book.request_refresh();
                    }
                    if position.is_some() { "Your signed position was recorded".into() } else { "Agreement edition published".into() }
                } else if let Some(persona) = v["persona"].as_str() {
                    self.persona = persona.to_owned();
                    "Persona created".into()
                } else if let (Some(accepted), Some(brief)) = (v["accepted"].as_bool(), v["reviewed_brief"].as_str()) {
                    let verdict = if accepted { "Edition accepted" } else { "Changes requested" };
                    format!("{verdict} against brief {}", brief.rsplit_once('@').map_or(brief, |(_, n)| n))
                } else if let Some(requests) = v["decision_requests"].as_array() {
                    if let Some(work) = v["work"].as_str().filter(|w| !w.is_empty()) {
                        self.select_activity(work);
                    }
                    format!("Requested new decisions from {}", counted(requests.len() as u64, "persona", "personas"))
                } else if let Some(resumed) = v["resumed"].as_str() {
                    if let Some(work) = v["work"].as_str().filter(|w| !w.is_empty()) {
                        self.select_activity(work);
                    }
                    format!("Requested a new decision from {}", self.label(resumed))
                } else if v["configuration"].is_string() {
                    format!("Saved reasoning settings · {} at {} effort", s(&v["selected"],"model"), s(&v["selected"],"effort"))
                } else if v["workspace_connection"] == "codex_oauth" {
                    if let Some(m) = v["models_updated"]["model"].as_str().filter(|s| !s.is_empty()) {
                        let e = v["models_updated"]["effort"].as_str().unwrap_or("");
                        if e.is_empty() {
                            format!("Codex account connected · updated personas to {m}")
                        } else {
                            format!("Codex account connected · updated personas to {m} ({e})")
                        }
                    } else if let Some(e) = v["models_updated"]["effort"].as_str().filter(|s| !s.is_empty()) {
                        format!("Codex account connected · updated reasoning effort to {e}")
                    } else {
                        "Codex account connected · each persona kept its model and reasoning effort".into()
                    }
                } else if v["workspace_connection"] == "platform_key_file" {
                    if let Some(m) = v["models_updated"]["model"].as_str().filter(|s| !s.is_empty()) {
                        let e = v["models_updated"]["effort"].as_str().unwrap_or("");
                        if e.is_empty() {
                            format!("OpenAI key file selected · updated personas to {m}")
                        } else {
                            format!("OpenAI key file selected · updated personas to {m} ({e})")
                        }
                    } else {
                        "OpenAI key file selected · each persona kept its model and reasoning effort".into()
                    }
                } else if v["workspace_connection"] == "openrouter_key_file" {
                    if let Some(m) = v["models_updated"]["model"].as_str().filter(|s| !s.is_empty()) {
                        let e = v["models_updated"]["effort"].as_str().unwrap_or("");
                        if e.is_empty() {
                            format!("OpenRouter API key connected · updated personas to {m}")
                        } else {
                            format!("OpenRouter API key connected · updated personas to {m} ({e})")
                        }
                    } else {
                        "OpenRouter API key connected · each persona kept its model and reasoning effort".into()
                    }
                } else if matches!(
                    v["workspace_connection"].as_str(),
                    Some("anthropic_key_file" | "anthropic")
                ) {
                    format_connection_notice(
                        ai_personas::provider::AccessMode::AnthropicApiKey,
                        &v,
                        "personas configured for Anthropic",
                    )
                } else if matches!(
                    v["workspace_connection"].as_str(),
                    Some("gemini_key_file" | "gemini")
                ) {
                    format_connection_notice(
                        ai_personas::provider::AccessMode::GeminiApiKey,
                        &v,
                        "personas configured for Gemini API",
                    )
                } else if matches!(
                    v["workspace_connection"].as_str(),
                    Some("remote_endpoint" | "remote")
                ) {
                    format_connection_notice(
                        ai_personas::provider::AccessMode::RemoteEndpoint,
                        &v,
                        "personas configured for remote endpoint",
                    )
                } else if v["workspace_connection"] == "local_llm" {
                    if v["changed"] == false {
                        "Local LLM settings unchanged".into()
                    } else {
                        "Local LLM connected · personas configured for local inference".into()
                    }
                } else if v["workspace_connection"] == "colab_cli" {
                    let launch = self.pending_colab_launch_info.take();
                    let colab_booting =
                        ai_personas::colab_cli::in_flight_colab_boot_status().is_some();
                    let colab_live = ai_personas::colab_cli::load_live_colab_state()
                        .filter(|s| s.status.eq_ignore_ascii_case("running"));
                    let auto_resumed = v["auto_resumed_personas"].as_u64().unwrap_or(0);
                    let actually_ready = !colab_booting
                        && colab_live.is_some()
                        && launch.as_ref().is_none_or(|l| l.already_running_match);
                    if let Some(live_ref) = colab_live.as_ref() {
                        if !actually_ready
                            || launch.as_ref().is_some_and(|l| l.already_running_match)
                        {
                            self.remember_observed_colab_boot(live_ref);
                        }
                    }
                    if !actually_ready {
                        self.colab_launch_dispatched_at = Some(Instant::now());
                        self.colab_launch_prior_started_unix =
                            colab_live.as_ref().map(|s| s.started_unix);
                        if colab_booting {
                            self.colab_boot_was_in_flight = true;
                        }
                        let resume_tail = if auto_resumed > 0 {
                            format!(
                                "{} auto-resumed and will run as soon as ready.",
                                counted(auto_resumed, "persona", "personas")
                            )
                        } else {
                            "personas will run as soon as ready.".to_owned()
                        };
                        match launch {
                            Some(info) if info.same_vm_switch && !info.short_model.is_empty() => {
                                format!(
                                    "Switching Google Colab model to {} on {} — {resume_tail}",
                                    info.short_model, info.target_hw
                                )
                            }
                            Some(info) if info.is_switch => {
                                if info.short_model.is_empty() {
                                    format!(
                                        "Switching Google Colab to {} — {resume_tail}",
                                        info.target_hw
                                    )
                                } else {
                                    format!(
                                        "Switching Google Colab to {} · {} — {resume_tail}",
                                        info.target_hw, info.short_model
                                    )
                                }
                            }
                            Some(info) => {
                                if info.short_model.is_empty() {
                                    format!(
                                        "Starting Google Colab ({}) — {resume_tail}",
                                        info.target_hw
                                    )
                                } else {
                                    format!(
                                        "Starting Google Colab ({} · {}) — {resume_tail}",
                                        info.target_hw, info.short_model
                                    )
                                }
                            }
                            None => format!("Starting Google Colab — {resume_tail}"),
                        }
                    } else if v["changed"] == false && auto_resumed == 0 {
                        "Google Colab settings unchanged".into()
                    } else {
                        let detail = launch.map(|info| {
                            if info.short_model.is_empty() {
                                info.target_hw
                            } else {
                                format!("{} · {}", info.target_hw, info.short_model)
                            }
                        });
                        match (detail, auto_resumed) {
                            (Some(desc), n) if n > 0 => format!(
                                "Google Colab connected ({desc}) · auto-resumed {}",
                                counted(n, "persona", "personas")
                            ),
                            (Some(desc), _) => format!(
                                "Google Colab connected ({desc}) · personas configured for Colab CLI inference"
                            ),
                            (None, n) if n > 0 => format!(
                                "Google Colab connected · auto-resumed {}",
                                counted(n, "persona", "personas")
                            ),
                            (None, _) => {
                                "Google Colab connected · personas configured for Colab CLI inference"
                                    .into()
                            }
                        }
                    }
                } else if v["operator_receipt"].is_string() {
                    if v["success"]!=true {"Render failed · compiler receipt opened".into()}
                    else if v["warnings"].as_array().is_some_and(|w|!w.is_empty()) {"Mesh rendered with compiler warnings".into()}
                    else {"Mesh rendered".into()}
                } else if v["installation"].is_string() {
                    format!("Workspace compiler available · {}",s(&v["record"],"compiler_version"))
                } else if let Some(archive) = v["archive"].as_str() {
                    format!("Backup saved to {archive}")
                } else if v["reference"].as_str().is_some_and(|r|r.starts_with("human_request:")) {
                    self.inbox.response_saved(v["reference"].as_str().unwrap());
                    "Human update recorded".into()
                } else if let (Some(work), Some(event), Some(brief)) = (v["work"].as_str(), v["event"].as_i64(),
                    v["reference"].as_str().filter(|r| r.starts_with("work:") && v["prior_brief"].is_string())) {
                    self.delivery_reader.close();
                    self.select_activity(work);
                    self.tool = Some(Tool::Activity);
                    self.live_board.show_event(work, event, self.cursor);
                    format!("Amendment saved · brief {}", brief_terms::revision(brief))
                } else if let Some(state) = v["state"].as_str() {
                    format!("Scheduling {state}")
                } else if v["broadcast"] == true
                    && (v["event"].is_i64() || v["events"].is_array())
                {
                    let count = v["recipients"]
                        .as_array()
                        .map(|a| a.len())
                        .filter(|&n| n > 0)
                        .or_else(|| v["events"].as_array().map(|a| a.len()))
                        .unwrap_or(0);
                    if count > 1 {
                        format!("Message sent to {count} colleagues")
                    } else {
                        "Message sent".into()
                    }
                } else if v["event"].is_i64() && v["stopped_participation_resumed"].is_boolean() {
                    "Message sent".into()
                } else {
                    "Workspace updated".into()
                };
            }
            Err(e) => self.error = Some(e),
        }
        self.mark_poll_stale();
    }
    fn records(&self, key: &str) -> &[Value] {
        self.snapshot.status[key]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }
    fn label<'a>(&'a self, id: &'a str) -> &'a str {
        self.home_index.persona_label(id)
    }
    fn selected_person(&self) -> Value {
        self.records("personas")
            .iter()
            .find(|p| p["body"]["id"] == self.persona)
            .map(|p| p["body"].clone())
            .unwrap_or(Value::Null)
    }
    fn participation(&self, id: &str) -> Value {
        self.records("participation")
            .iter()
            .find(|p| p["body"]["persona"] == id && p["body"]["work"] == self.work)
            .map(|p| p["body"].clone())
            .unwrap_or(Value::Null)
    }
    fn task_title(&self) -> &str {
        self.home_index.activity(&self.work).map(|a| a.title.as_str()).unwrap_or("Your workspace")
    }
    fn color(&self, id: &str) -> Color32 {
        self.stage
            .model
            .persona(id)
            .map(|p| p.color)
            .unwrap_or_else(|| theme::persona_color(id))
    }
    pub(super) fn persona_sigil_spec(
        &self,
        id: &str,
        work_filter: Option<&str>,
    ) -> design::PersonaSigilSpec {
        if self.error.is_none() && self.stage.model.records_generation > 0 {
            if let Some(person) = self.stage.model.persona(id) {
                if work_filter.is_none() || person.work.as_deref() == work_filter {
                    return person.sigil;
                }
            }
        }
        let cache_key = (
            self.home_index.generation,
            self.snapshot_generation,
            self.snapshot.active.len(),
            self.snapshot.active_effects.len(),
            runner_workers_sig(&self.runner_observation),
        );
        {
            let cache = self.persona_sigil_cache.borrow();
            if cache.key == cache_key {
                let hit = match work_filter {
                    None => cache.global.get(id).copied(),
                    Some(work) => cache.by_work.get(work).and_then(|m| m.get(id)).copied(),
                };
                if let Some(spec) = hit {
                    return spec;
                }
            }
        }
        let spec = self.compute_persona_sigil_spec(id, work_filter);
        {
            let mut cache = self.persona_sigil_cache.borrow_mut();
            if cache.key != cache_key {
                cache.global.clear();
                cache.by_work.clear();
                cache.key = cache_key;
            }
            match work_filter {
                None => {
                    cache.global.insert(id.to_owned(), spec);
                }
                Some(work) => {
                    if !cache.by_work.contains_key(work)
                        && cache.by_work.len() >= PERSONA_SIGIL_CACHE_MAX_WORKS
                    {
                        cache.by_work.clear();
                    }
                    cache
                        .by_work
                        .entry(work.to_owned())
                        .or_default()
                        .insert(id.to_owned(), spec);
                }
            }
        }
        spec
    }
    fn compute_persona_sigil_spec(
        &self,
        id: &str,
        work_filter: Option<&str>,
    ) -> design::PersonaSigilSpec {
        let eval_axes = |eval: &ai_personas::persona_model::Evaluation| -> Option<[f32; 12]> {
            let mut out = [0.0_f32; 12];
            let mut count = 0usize;
            for (slot, axis) in out.iter_mut().zip(design::CANONICAL_AXES.iter()) {
                if let Some(val) = eval
                    .outputs
                    .get(*axis)
                    .map(|o| o.value)
                    .filter(|v| v.is_finite())
                {
                    *slot = (val as f32).clamp(-1.0_f32, 1.0_f32);
                    count += 1;
                }
            }
            (count > 0).then_some(out)
        };
        let (live_eval, baseline_eval, basis_code, _) =
            widgets::persona_live_eval(self, id, work_filter);
        let contextual = basis_code == "contextual";
        let inclinations = live_eval.and_then(eval_axes);
        let baseline = baseline_eval.and_then(eval_axes);
        let epoch = self
            .records("personas")
            .iter()
            .find(|p| p["body"]["id"] == id)
            .and_then(|p| p["body"]["epoch"].as_u64())
            .unwrap_or(0);
        let vad = live_eval.filter(|_| contextual).and_then(|ev| {
            let read = |key: &str| {
                ev.appraisal
                    .features
                    .get(key)
                    .and_then(|f| f.value)
                    .filter(|v| v.is_finite())
                    .map(|v| (v as f32).clamp(-1.0_f32, 1.0_f32))
            };
            Some([read("valence")?, read("arousal")?, read("dominance")?])
        });
        let has_worker = match (&self.runner_observation, work_filter) {
            (
                ai_personas::neural::live::RunnerObservation::Observed { workers, .. },
                Some(work),
            ) => workers.get(id).is_some_and(|w| w == work),
            (
                ai_personas::neural::live::RunnerObservation::Observed { workers, .. },
                None,
            ) => workers.contains_key(id),
            _ => false,
        };
        let has_active_call = self.snapshot.active.iter().any(|call| {
            let work = s(call, "work");
            call["actor"] == id
                && self.runner_observation.has_worker(work, id)
                && work_filter.is_none_or(|w| work == w)
                && matches!(
                    call["state"].as_str(),
                    Some(
                        "dispatched"
                            | "probe_dispatched"
                            | "prepared"
                            | "probe_prepared"
                            | "responded"
                    )
                )
        });
        let has_active_effect = self.snapshot.active_effects.iter().any(|effect| {
            let work = s(effect, "work");
            effect["actor"] == id
                && effect["state"] == "dispatched"
                && work_filter.is_none_or(|w| work == w)
                && (self.runner_observation.has_worker(work, id) || effect["job"].is_string())
        });
        let mut spec = design::PersonaSigilSpec::seeded(id);
        spec.inclinations = inclinations;
        spec.baseline = baseline;
        spec.epoch = epoch;
        spec.vad = vad;
        spec.contextual = contextual;
        spec.active = has_worker || has_active_call || has_active_effect;
        spec
    }
    pub(super) fn is_persona(&self, id: &str) -> bool {
        !id.is_empty() && self.records("personas").iter().any(|p| p["body"]["id"] == id)
    }
    pub(super) fn paint_persona_sigil(
        &self,
        ui: &egui::Ui,
        rect: egui::Rect,
        id: &str,
        work_filter: Option<&str>,
    ) {
        if !ui.is_rect_visible(rect) {
            return;
        }
        let spec = self.persona_sigil_spec(id, work_filter);
        design::persona_sigil(ui, rect, self.label(id), self.color(id), &spec);
    }
    pub(super) fn persona_avatar(
        &self,
        ui: &mut egui::Ui,
        id: &str,
        diameter: f32,
    ) -> egui::Response {
        let side = if diameter.is_finite() {
            diameter.max(1.0_f32)
        } else {
            1.0_f32
        };
        let (rect, response) =
            ui.allocate_exact_size(egui::Vec2::splat(side), egui::Sense::hover());
        self.paint_persona_sigil(ui, rect, id, None);
        response
    }
    fn save_layout(&self) {
        if let Ok(bytes) = serde_json::to_vec_pretty(&self.layout) {
            if let Some(tx) = &self.layout_save_tx {
                if tx.send((self.root.clone(), bytes.clone())).is_ok() {
                    return;
                }
            }
            write_layout_atomic(&self.root, &bytes);
        }
    }
    fn flush_layout_saver(&mut self) {
        self.save_layout();
        drop(self.layout_save_tx.take());
        if let Some(handle) = self.layout_save_thread.take() {
            let _ = handle.join();
        }
    }
    fn reap_workers(&mut self) {
        self.delivery_reader.shutdown();
        if let Some(worker) = DeferredWorker::take_inner(&mut self.delta_ledger_worker) {
            self.defer_drop(worker);
        }
        if let Some(service) = DeferredWorker::take_inner(&mut self.delta_service) {
            self.defer_drop(service);
        }
        if let Some(worker) = DeferredWorker::take_inner(&mut self.flow_worker) {
            self.defer_drop(worker);
        }
        let print_worker = std::mem::take(&mut self.print_worker);
        self.defer_drop(print_worker);
    }
}
impl Drop for App {
    fn drop(&mut self) {
        if let Some(Dialog::Settings(form)) = &mut self.dialog {
            form.cancel_local_llm_pull();
            form.cancel_colab_start();
        }
        self.stop_monitor();
        self.reap_workers();
    }
}
impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        let _timing = super::timings::frame(ctx, frame);
        design::record_frame_metrics(ctx);
        self.drain(ctx);
        if self.workcell_refresh_pending {
            const WORKCELL_REFRESH_MIN_INTERVAL: Duration = Duration::from_millis(2500);
            match self.last_workcell_refresh {
                Some(last) if last.elapsed() < WORKCELL_REFRESH_MIN_INTERVAL => {
                    let mut rem = WORKCELL_REFRESH_MIN_INTERVAL.saturating_sub(last.elapsed());
                    if design::is_software_gl() {
                        rem = rem.max(design::software_gl_stream_interval());
                    }
                    ctx.request_repaint_after(rem);
                }
                _ => {
                    self.workcell_refresh_pending = false;
                    self.last_workcell_refresh = Some(Instant::now());
                    self.fabric.refresh_workcell_async();
                }
            }
        }
        self.poll(ctx);
        self.poll_colab_boot_and_sync(ctx);
        let _ = self.fabric.poll();
        if self.was_external_runner_observed
            && !self.fabric.probing
            && matches!(
                self.runner_observation,
                ai_personas::neural::live::RunnerObservation::Unobserved
            )
        {
            self.was_external_runner_observed = false;
            self.fabric.refresh_async();
            ctx.request_repaint();
        }
        if !self.auto_bind_attempted
            && !self.snapshot.status.is_null()
            && !self.running
            && !self.runner_observed()
            && !self.busy
        {
            let has_active_wire = self.records("personas").iter().any(|p| {
                let mode = p["body"]["provider"]["mode"].as_str().unwrap_or("").trim();
                let model = p["body"]["provider"]["model"].as_str().unwrap_or("").trim();
                !mode.is_empty()
                    && !model.is_empty()
                    && !model.eq_ignore_ascii_case("unconfigured")
                    && !model.starts_with('<')
            });
            self.auto_bind_attempted = true;
            if !has_active_wire {
                let root = self.root.clone();
                let ctx_c = ctx.clone();
                std::thread::spawn(move || {
                    if let Ok(Some(_)) =
                        ai_personas::neural::auto_bind_logged_in_subscription(&root)
                    {
                        ctx_c.request_repaint();
                    }
                });
            }
        }
        if DeferredWorker::is_live(&self.delta_service) {
            self.delta_service.begin_frame();
            self.delta_service.poll_results();
        }
        if DeferredWorker::is_live(&self.delta_ledger_worker) {
            if let Some(ledger) = self.delta_ledger_worker.poll() {
                let advanced = ledger.generation != self.delta_ledger.generation;
                let prev = std::mem::replace(&mut self.delta_ledger, ledger);
                self.defer_drop(prev);
                if advanced && DeferredWorker::is_live(&self.delta_service) {
                    let prefetch_n = if design::is_software_gl() { 1 } else { 4 };
                    for rev in self.delta_ledger.latest_revisions(prefetch_n).into_iter().rev() {
                        self.delta_service.request(
                            rev.delta_key(),
                            super::delta::service::Priority::Prefetch,
                        );
                    }
                }
            }
        }
        if DeferredWorker::is_live(&self.flow_worker) {
            let (maybe_flow, details) = self.flow_worker.poll();
            if let Some(ledger) = maybe_flow {
                let prev = std::mem::replace(&mut self.flow_ledger, ledger);
                self.defer_drop(prev);
            }
            for (key, detail) in details {
                self.flow_details.insert(key, detail);
            }
            if !self.flow_worker.is_alive() {
                self.flow_details.clear_in_flight();
            }
        }
        self.find_shortcut(ctx);
        if let Some(Dialog::Settings(form)) = &mut self.dialog {
            form.poll_local_llm_if_pulling(ctx);
            form.poll_colab_if_starting(ctx);
            form.poll_colab_if_stopping(ctx);
        }
        let local_llm_pulling = matches!(
            &self.dialog,
            Some(Dialog::Settings(form)) if form.is_pulling_local_llm()
        );
        let colab_starting = matches!(
            &self.dialog,
            Some(Dialog::Settings(form)) if form.is_starting_colab()
        );
        let colab_stopping = matches!(
            &self.dialog,
            Some(Dialog::Settings(form)) if form.is_stopping_colab()
        );
        let active_close_work = self.running
            || self.command_bench.executing()
            || self.busy
            || local_llm_pulling
            || colab_starting
            || colab_stopping;
        if ctx.input(|i| i.viewport().close_requested()) && active_close_work {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if !self.closing {
                self.closing = true;
                if let Some(Dialog::Settings(form)) = &mut self.dialog {
                    form.cancel_local_llm_pull();
                    form.cancel_colab_start();
                }
                if self.running || self.command_bench.executing() {
                    self.finish_following();
                    if self.following.is_none() || self.command_bench.executing() {
                        self.command(
                            ctx,
                            Command::Control {
                                scope: "global".into(),
                                state: "paused".into(),
                                reason: "Desktop window closed by user".into(),
                            },
                        );
                    }
                } else if local_llm_pulling {
                    self.notice =
                        "Closing… cancelling active Local LLM download / startup…".into();
                } else if colab_starting {
                    self.notice =
                        "Closing… cancelling active Google Colab provisioning…".into();
                } else if colab_stopping {
                    self.notice =
                        "Closing… waiting for Google Colab VM release to finish…".into();
                } else if self.busy {
                    self.notice =
                        "Closing… waiting for the active workspace action to finish…".into();
                }
            }
        }
        let still_pulling = matches!(
            &self.dialog,
            Some(Dialog::Settings(form))
                if form.is_pulling_local_llm()
                    || form.is_starting_colab()
                    || form.is_stopping_colab()
        );
        if self.closing
            && !self.running
            && !self.command_bench.executing()
            && !self.busy
            && !still_pulling
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        self.stage_shell(ctx);
        self.file_history_window(ctx);
        self.print_preview_window(ctx);
        let mut bench = std::mem::take(&mut self.command_bench);
        bench.window(ctx,self);
        self.command_bench = bench;
        if matches!(self.dialog, Some(Dialog::Settings(_))) {
            self.settings_dialog(ctx);
        } else {
            self.dialogs(ctx);
        }
        if self.dialog.is_none() && self.submitting_dialog {
            self.submitting_dialog = false;
            self.submitting_dialog_variant = None;
        }
        self.sources_window(ctx);
        self.intake_window(ctx);
        self.message_receipt_window(ctx);
        self.packet_changes_window(ctx);
        self.finding_notice_window(ctx);
        self.rejection_window(ctx);
        if let Some(reference) = self.encounter.show(ctx, &self.root, &self.snapshot.status) {
            self.open_resource(ctx, reference);
        }
        self.role_receipts_window(ctx);
        self.export_window(ctx);
        self.workspace_find_window(ctx);
        if self.requested_activities.is_open() {
            let wf = self
                .requested_activities
                .work_id()
                .map(str::to_owned)
                .or_else(|| (!self.work.is_empty()).then(|| self.work.clone()));
            let cache_valid = self.requested_activities_sigils.as_ref().is_some_and(|c| {
                c.snapshot_generation == self.snapshot_generation && c.work_filter == wf
            });
            if !cache_valid {
                let sigils: BTreeMap<String, design::PersonaSigilSpec> = self
                    .records("personas")
                    .iter()
                    .filter_map(|p| {
                        let id = s(&p["body"], "id");
                        (!id.is_empty())
                            .then(|| (id.to_owned(), self.persona_sigil_spec(id, wf.as_deref())))
                    })
                    .collect();
                self.requested_activities_sigils = Some(RequestedActivitiesSigilCache {
                    snapshot_generation: self.snapshot_generation,
                    work_filter: wf,
                    sigils,
                });
            }
            let action = if let Some(cache) = self.requested_activities_sigils.as_ref() {
                self.requested_activities.show(
                    ctx,
                    &self.root,
                    &self.snapshot.status,
                    &self.snapshot.assets,
                    self.cursor,
                    &cache.sigils,
                )
            } else {
                None
            };
            if let Some(action) = action {
                match action {
                    requested_activities::Action::Inspect(r) if r.starts_with("delivery:") => {
                        self.delivery_reader.close();
                        self.open_issued_package(ctx, &r)
                    }
                    requested_activities::Action::Inspect(r) => self.open_choice_or_record(ctx, r),
                    requested_activities::Action::OpenWork(id) => {
                        self.delivery_reader.close();
                        self.open_home_activity(&id)
                    }
                }
            }
        } else if self.requested_activities_sigils.is_some() {
            self.requested_activities_sigils = None;
        }
        if let Some(reference)=self.mesh_profile.show(ctx,&self.root,&self.operator){self.open_resource(ctx,reference);}
        if let Some(action)=self.package_reviews.show(ctx,&self.root,&self.operator,&self.snapshot.status) {
            match action {
                package_reviews::Action::Inspect(r) => self.open_resource(ctx,r),
                package_reviews::Action::Save(f) => self.save_review_file(f),
            }
        }
        if let Some(reference) = self.asset_feedback.show(ctx, &self.root, &self.operator, &self.snapshot.status) {
            self.open_resource(ctx, reference);
        }
        if let Some(reference)=self.library_search.show(ctx,&self.root){
            self.open_resource(ctx,reference);
        }
        if let Some(action) = self.question_history.show(ctx, &self.root, &self.snapshot.status) {
            match action {
                question_history::Action::Record(r) => self.open_resource(ctx, r),
                question_history::Action::Generation { owner, decision, origin } => self.open_generation(ctx, owner, decision, Some(origin)),
                question_history::Action::Paths { decision, owner, utc } => self.character_paths.open_query(
                    ctx, &self.root, &owner, &utc, ai_personas::neural::character_paths::Query {
                        decision, axis: None, hidden_unit: None, compare: None,
                    },
                ),
            }
        }
        if let Some(reference) = self.character_paths.show(ctx, &self.root, &self.snapshot.candidates, &self.snapshot.status) {
            self.open_choice_or_record(ctx, reference);
        }
        if let Some(name) = self.operator_desk.show(ctx, &self.root, &self.operator) {
            self.notice = format!("Starting another desk · {name}");
        }
        // Quiet-tick font atlas size guard: when idle, reclaim oversized (>12 MiB)
        // font atlas textures once and bump `THEME_EPOCH` so galley caches clear cleanly.
        if !self.stage_any_live() {
            let atlas_bytes = ctx.fonts_mut(|f| {
                let [w, h] = f.font_image_size();
                w.saturating_mul(h).saturating_mul(4)
            });
            if atlas_bytes > 12 * 1024 * 1024 {
                if !self.font_atlas_reset_for_oversize
                    && self
                        .last_font_atlas_reset
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(60))
                {
                    self.font_atlas_reset_for_oversize = true;
                    self.last_font_atlas_reset = Some(Instant::now());
                    theme::reset_fonts_cleanly(ctx);
                }
            } else {
                self.font_atlas_reset_for_oversize = false;
            }
        }
        self.nudge_monitor_if_requested();
        self.exiting_to_workspace_or_library =
            self.show_library || self.switch_workspace.is_some();
    }
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(Dialog::Settings(form)) = &mut self.dialog {
            form.cancel_local_llm_pull();
            form.cancel_colab_start();
        }
        self.stop_monitor();
        self.finish_following();
        self.layout.focus = self.focus.clone();
        self.print_preview = None;
        self.reap_workers();
        self.flush_layout_saver();
        self.viewer.destroy();
        self.files.destroy();
        self.delivery_desk.release();
        if !self.exiting_to_workspace_or_library {
            ai_personas::local_llm::runtime::stop_if_owned_by_pid(std::process::id());
            let _ = ai_personas::colab_cli::runtime::stop_if_owned_by_pid(std::process::id());
        }
    }
}
fn s<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap_or("")
}
fn activity_title(work: &Value) -> &str {
    match work["original_need"].as_str().filter(|s| !s.trim().is_empty()) {
        Some(need) => need,
        None if work["kind"] == "social" => "Open conversation",
        None => "Untitled activity",
    }
}
fn title(s: &str) -> String {
    let mut c = s.replace('_', " ").chars().collect::<Vec<_>>();
    if let Some(first) = c.first_mut() {
        first.make_ascii_uppercase();
    }
    c.into_iter().collect()
}
fn excerpt(text: &str, max: usize) -> String {
    document::excerpt(text, max)
}
fn number(value: u64) -> String {
    let s = value.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',')
        }
        out.push(c);
    }
    out
}
fn counted(n: u64, singular: &str, plural: &str) -> String {
    format!("{} {}", number(n), if n == 1 { singular } else { plural })
}
fn asset_size(asset: &Value) -> String {
    asset["size"].as_u64().map(size).unwrap_or_else(|| "Bytes missing".into())
}
fn size(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}
fn time_label(ts: i64) -> String {
    format!(
        "{:02}:{:02}:{:02} UTC",
        ts.rem_euclid(86400) / 3600,
        ts.rem_euclid(3600) / 60,
        ts.rem_euclid(60)
    )
}
/// A continuing identity keeps its hue when someone joins, leaves or is
/// filtered out. Names and exact IDs, not colours, distinguish people.
fn persona_label<'a>(status: &'a Value, id: &'a str) -> &'a str {
    status["personas"].as_array().into_iter().flatten()
        .find(|p| p["body"]["id"] == id)
        .and_then(|p| p["body"]["label"].as_str()).unwrap_or(id)
}

pub(super) use theme::persona_color;
fn eyebrow(ui: &mut Ui, text: &str) {
    ui.label(
        RichText::new(text.to_uppercase())
            .monospace().size(11.0_f32)
            .color(theme::palette(ui).muted)
            .extra_letter_spacing(1.2),
    );
}
fn section(ui: &mut Ui, label: &str, detail: &str) {
    ui.horizontal(|ui| {
        ui.label(design::semibold(label, theme::BODY_TEXT).color(theme::palette(ui).text));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.small(detail);
        });
    });
    ui.add_space(7.0_f32);
}
fn card(ui: &Ui) -> egui::Frame {
    egui::Frame::new()
        .fill(theme::palette(ui).panel)
        .stroke(Stroke::new(1.0_f32, theme::palette(ui).border))
        .corner_radius(6)
        .inner_margin(12)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checked_sub_instant_handles_normal_and_underflow_without_panicking() {
        let now = Instant::now();
        assert_eq!(checked_sub_instant(now, Duration::ZERO), now);
        // `Duration::MAX` overflows Instant subtraction on every platform (including Linux
        // signed `tv_sec`) and must fall back cleanly to `now` without panicking.
        let fallback = checked_sub_instant(now, Duration::MAX);
        assert_eq!(fallback, now);
        assert!(checked_sub_instant(now, Duration::from_secs(3)) <= now);
    }

    #[test]
    fn decisions_generation_is_strictly_monotonic() {
        let g1 = next_decisions_generation();
        let g2 = next_decisions_generation();
        let g3 = next_decisions_generation();
        assert!(g1 > 0);
        assert!(g1 < g2);
        assert!(g2 < g3);
    }
}
