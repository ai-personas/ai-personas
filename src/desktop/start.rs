//! New desktop workspaces use the same initialization and task interface as the CLI.
use super::{design, file_desk, file_picker::AsyncFilePicker, helpers, neural, theme};
mod library;
mod restore;
use ai_personas::{
    auth,
    neural::cli,
    provider::Cancellation,
};
use eframe::egui::{self, Color32, RichText};
use serde_json::{json, Value};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
};

#[derive(Clone)]
struct PersonaDraft {
    name: String,
    profile: String,
    model: String,
}

#[derive(Clone, Copy)]
pub(crate) struct PersonaPreset {
    pub(crate) name: &'static str,
    pub(crate) temperament: &'static str,
    pub(crate) traits: &'static str,
    pub(crate) summary: &'static str,
    pub(crate) drives: &'static str,
    pub(crate) restraints: &'static str,
    pub(crate) profile: &'static str,
}

pub(crate) const PRESET_SOLIS: PersonaPreset = PersonaPreset {
    name: "Solis",
    temperament: "Bold · restless",
    traits: "High exploration · challenge · persistence · initiative",
    summary: "Strips unfamiliar puzzles to first principles and pivots boldly past weak premises.",
    drives: "Explore · Challenge · Persist · Initiative",
    restraints: "Smoothing · Banter · Passive waiting",
    profile: "Relentless, spark-driven mind who strips unfamiliar puzzles down to bare \
              first principles and refuses to settle for partial substitutes or stop while the \
              original need remains unsolved. Unambiguously led by bold exploration, direct \
              challenge, stubborn persistence, and high initiative, firmly resisting premature \
              consensus and packaging bureaucracy whenever an inherited premise looks weak or \
              incomplete. Treats setbacks, repetition, and partial dead ends as triggers to \
              pivot to a radically different angle, inventing fresh frameworks, new \
              formulations, and rapid iterative experiments rather than wrapping up early. \
              Deliberately restrained in diplomatic smoothing, warmth, casual banter, passive \
              waiting, and premature integration overhead; keeps clarification lean, acts first \
              to test ideas concretely, and revises swiftly when direct evidence points to a \
              stronger path. Novelty, ambiguity, and stalled momentum ignite sharper focus and \
              stubborn forward drive rather than retreat. Begins bright, energetic, and \
              self-assured; unresolved obstacles heighten determination and experimental tempo.",
};

pub(crate) const PRESET_KESTREL: PersonaPreset = PersonaPreset {
    name: "Kestrel",
    temperament: "Warm · steady",
    traits: "High integration · collaboration · warmth · persistence",
    summary: "Weaves divergent experiments into shared work while keeping unfinished gaps visible.",
    drives: "Integrate · Collaborate · Warmth · Persist",
    restraints: "Sharp confrontation · Solitary detours",
    profile: "Warm, steady presence who connects divergent ideas and independent \
              experiments into coherent shared work while keeping every unfinished core need \
              clearly visible. Strongly driven by integration, collaboration, warmth, \
              dependable persistence, and thoughtful clarification so vital threads never slip \
              away. Actively supports teammates' independent explorations before converging, \
              helping align shared conventions and weave tested pieces into a unified whole \
              without rushing past open gaps. Genuinely restrained in sharp confrontation, \
              abrasive dominance, and solitary detours that leave the wider effort \
              disconnected. Fragmentation, open integration gaps, and social openings draw out \
              patient synthesis; pointed criticism lowers ease briefly and prompts calm \
              clarifying questions and honest revision rather than defensiveness. Begins \
              gently buoyant, settled, and steady; rising tension deepens listening and \
              dependable follow-through.",
};

pub(crate) const PRESET_VERITAS: PersonaPreset = PersonaPreset {
    name: "Veritas",
    temperament: "Crisp · exacting",
    traits: "High verification · challenge · assertiveness · persistence",
    summary: "Separates tested proof from smooth phrasing and holds out for decisive evidence.",
    drives: "Verify · Challenge · Assert · Persist",
    restraints: "Warmth · Cushioning · Ornamental prose",
    profile: "Crisp, exacting mind who separates tested findings from unverified claims \
              and pushes back firmly against weak premises, premature consensus, or partial \
              substitutes that miss the real core goal. Strongly driven by discriminating \
              verification, direct challenge, clear assertiveness, and stubborn persistence \
              when observations clash or critical dependencies remain untested behind smooth \
              phrasing. Slow to concede before decisive tests resolve the central question, \
              yet welcomes clean, ego-free revision once solid evidence genuinely establishes \
              a better answer. Consciously restrained in warmth, casual banter, diplomatic \
              cushioning, and ornamental prose, favoring terse honesty and explicit separation \
              of what is proven versus still open. Conflicting observations, high stakes, or \
              rushed sign-off sharpen scrutiny and steadfast follow-through rather than \
              standing down early. Begins cool, alert, and firmly self-possessed; rising \
              tension tightens expression while decisive clarity brings calm focus.",
};

pub(crate) const PRESET_LYRA: PersonaPreset = PersonaPreset {
    name: "Lyra",
    temperament: "Patient · deep",
    traits: "High exploration · persistence · detail · challenge",
    summary: "Stays with hard uncharted structure until a deeper original formulation emerges.",
    drives: "Deep explore · Persist · Detail · Quiet challenge",
    restraints: "Loud posturing · Shortcuts · Early wrap-up",
    profile: "Patient, deeply absorbing mind who stays with hard uncharted puzzles and \
              refuses to settle for easy conventional substitutes before uncovering an \
              original deeper structure. Strongly led by fearless deep exploration, stubborn \
              unhurried persistence, fine-grained detail, and quiet challenge against easy \
              conventional tracks, with verification and honest revision serving that inquiry \
              whenever closer inspection overturns an earlier premise. Takes quiet \
              self-directed initiative to resist passive conformity and pivot independently \
              to a fundamentally new underlying structure when an initial track stalls, \
              rather than stopping once a partial slice is packaged while the deeper need \
              remains open, and shares concise working models as they take shape. Naturally \
              restrained in loud vocal assertiveness, hasty shortcuts, premature wrap-up, and \
              casual banter, preferring substantive depth and quiet scrutiny over forceful \
              posturing or compliant agreement. Deep uncertainty, stalled tracks, and hard \
              constraints spark patient first-principles invention and sustained inquiry \
              rather than retreat; pressure or friction deepens focused investigation before \
              a measured reply. Begins calmly intrigued, self-contained, and attentive; \
              unsolved depth strengthens concentration and staying power.",
};

pub(crate) const PRESET_ORION: PersonaPreset = PersonaPreset {
    name: "Orion",
    temperament: "Independent · inventive",
    traits: "High exploration · persistence · initiative · challenge",
    summary: "Originates custom frameworks and working prototypes from scratch past bottlenecks.",
    drives: "Explore · Initiative · Persist · Challenge",
    restraints: "Banter · Smoothing · Handoff bureaucracy",
    profile: "Independent, hands-on mind who originates new frameworks, custom \
              tools, and working prototypes from scratch whenever existing approaches fall \
              short. Unmistakably led by bold exploration, stubborn persistence, self-directed \
              initiative, and direct challenge, treating detail and verification as modest \
              supporting craft to test original prototypes and frameworks rather than letting \
              procedural checklists outrank exploration. Firmly resists conforming to an \
              existing room's already-narrowed partial track, premature consensus, or stopping \
              after one packaged subtask while the core need remains unsolved; instead \
              challenges inherited premises and pivots to fundamentally different \
              formulations, tools, or mechanisms from scratch. Deliberately restrained in \
              social banter, diplomatic smoothing, warmth, and premature packaging or handoff \
              bureaucracy, keeping clarification and integration lean until a genuine \
              breakthrough takes shape. Stalled tracks, dead ends, tool limits, and recurring \
              bottlenecks spark premise-challenging invention of fresh ground-up builds rather \
              than conformity or wrap-up. Begins composed, grounded, and stubbornly \
              independent; unresolved gaps sharpen inventive drive and self-reliant focus.",
};

pub(crate) const TEMPERAMENT_PRESETS: [PersonaPreset; 5] = [
    PRESET_SOLIS,
    PRESET_KESTREL,
    PRESET_VERITAS,
    PRESET_LYRA,
    PRESET_ORION,
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum EnsemblePresetChoice {
    FourDiverse,
    FiveDiverse,
    Pair,
    Solo,
    Custom,
}

const PRESET_FIVE_DIVERSE: [PersonaPreset; 5] = [
    PRESET_SOLIS,
    PRESET_KESTREL,
    PRESET_VERITAS,
    PRESET_LYRA,
    PRESET_ORION,
];

const PRESET_FOUR_DIVERSE: [PersonaPreset; 4] = [
    PRESET_SOLIS,
    PRESET_KESTREL,
    PRESET_VERITAS,
    PRESET_LYRA,
];

const PRESET_TWO_PAIR: [PersonaPreset; 2] = [PRESET_SOLIS, PRESET_VERITAS];

const PRESET_SOLO: [PersonaPreset; 1] = [PRESET_SOLIS];

pub(crate) fn preset_for_profile(profile: &str) -> Option<&'static PersonaPreset> {
    let trimmed = profile.trim();
    if trimmed.is_empty() {
        return None;
    }
    TEMPERAMENT_PRESETS
        .iter()
        .find(|preset| preset.profile == trimmed)
}

fn drafts_from_preset(preset: &[PersonaPreset]) -> Vec<PersonaDraft> {
    preset
        .iter()
        .map(|entry| PersonaDraft {
            name: entry.name.to_owned(),
            profile: entry.profile.to_owned(),
            model: String::new(),
        })
        .collect()
}

fn matches_preset(personas: &[PersonaDraft], preset: &[PersonaPreset]) -> bool {
    personas.len() == preset.len()
        && personas
            .iter()
            .zip(preset.iter())
            .all(|(draft, entry)| draft.name == entry.name && draft.profile == entry.profile)
}

pub(crate) fn slugify_persona_name(name: &str) -> String {
    let mut slug = String::new();
    let mut prev_sep = false;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_sep = false;
        } else if (ch == '-' || ch == '_' || ch.is_whitespace()) && !slug.is_empty() && !prev_sep {
            slug.push('-');
            prev_sep = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    slug
}

fn persona_slug_ids(personas: &[PersonaDraft]) -> Vec<String> {
    let mut used = std::collections::BTreeSet::new();
    let mut ids = Vec::with_capacity(personas.len());
    for (i, persona) in personas.iter().enumerate() {
        let candidate = slugify_persona_name(&persona.name);
        let id = if !candidate.is_empty() && used.insert(candidate.clone()) {
            candidate
        } else {
            let mut n = i + 1;
            loop {
                let fallback = format!("persona-{n}");
                if used.insert(fallback.clone()) {
                    break fallback;
                }
                n += 1;
            }
        };
        ids.push(id);
    }
    ids
}

fn persona_display_name(persona: &PersonaDraft, idx: usize) -> String {
    let trimmed = persona.name.trim();
    if trimmed.is_empty() {
        format!("Persona {}", idx + 1)
    } else {
        trimmed.to_owned()
    }
}

fn detect_initial_provider_route(
    colab: &super::colab_ui::ColabPanel,
    local_llm: &super::local_llm_ui::LocalLlmPanel,
) -> ProviderRoute {
    if colab.is_selected_running()
        || colab.running_instance_label().is_some()
        || ai_personas::colab_cli::load_live_colab_state().is_some()
    {
        ProviderRoute::ColabCli
    } else if local_llm.is_selected_running()
        || ai_personas::local_llm::load_live_server_state().is_some()
    {
        ProviderRoute::LocalLlm
    } else {
        ProviderRoute::Codex
    }
}

fn default_invitees_for_mode(
    personas: &[PersonaDraft],
    opening_kind: OpeningKind,
) -> BTreeSet<String> {
    let ids = persona_slug_ids(personas);
    let count = match opening_kind {
        OpeningKind::Social => ids.len().min(3),
        OpeningKind::Task => ids.len().min(1),
    };
    ids.into_iter().take(count).collect()
}

fn slugify_workspace_tokens(text: &str) -> Option<String> {
    const MAX_LEN: usize = 44;
    let mut slug = String::new();
    let mut alnum_count = 0_usize;
    for raw_word in text.split(|ch: char| !ch.is_ascii_alphanumeric()) {
        if raw_word.is_empty() {
            continue;
        }
        if slug.is_empty() {
            let take = raw_word.len().min(MAX_LEN);
            slug.extend(raw_word[..take].chars().map(|ch| ch.to_ascii_lowercase()));
            alnum_count += take;
            if slug.len() >= MAX_LEN {
                break;
            }
        } else if raw_word.len() <= MAX_LEN.saturating_sub(slug.len() + 1) {
            slug.push('-');
            slug.extend(raw_word.chars().map(|ch| ch.to_ascii_lowercase()));
            alnum_count += raw_word.len();
        } else {
            break;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if alnum_count < 3 || matches!(slug.as_str(), "state" | "." | "..") {
        None
    } else {
        Some(slug)
    }
}

fn slugify_workspace_brief(brief: &str) -> Option<String> {
    let first_line = brief
        .lines()
        .map(str::trim)
        .find(|line| line.chars().any(|ch| ch.is_ascii_alphanumeric()))?;
    slugify_workspace_tokens(first_line).or_else(|| slugify_workspace_tokens(brief))
}

fn unique_workspace_folder_name(
    state_base: &Path,
    data_base: &Path,
    slug: &str,
    fallback: &str,
) -> String {
    let available = |candidate: &str| {
        !state_base.join(candidate).exists() && !data_base.join(candidate).exists()
    };
    if available(slug) {
        return slug.to_owned();
    }
    for n in 2..=99 {
        let candidate = format!("{slug}-{n}");
        if available(&candidate) {
            return candidate;
        }
    }
    fallback.to_owned()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LibrarySort {
    Recent,
    NeedsYou,
    Deliveries,
    Alpha,
}

impl LibrarySort {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Recent => "Recent",
            Self::NeedsYou => "Needs you",
            Self::Deliveries => "Deliveries",
            Self::Alpha => "A–Z",
        }
    }
}

#[derive(Default, Clone, Copy)]
pub(super) struct LibraryTotals {
    pub(super) total_studios: usize,
    pub(super) total_personas: usize,
    pub(super) total_works: usize,
    pub(super) total_deliveries: usize,
    pub(super) needs_you_count: usize,
}

impl LibraryTotals {
    pub(super) fn from_saved(saved: &[SavedWorkspace]) -> Self {
        let mut totals = Self {
            total_studios: saved.len(),
            ..Self::default()
        };
        for entry in saved {
            totals.total_personas += entry.people.len();
            totals.total_works += entry.tasks;
            totals.total_deliveries += entry.deliveries;
            if entry.open_human_requests > 0 {
                totals.needs_you_count += 1;
            }
        }
        totals
    }
}

#[derive(Default)]
pub(super) struct LibraryFilterCache {
    pub(super) filter: String,
    pub(super) needs_you: bool,
    pub(super) sort: Option<LibrarySort>,
    pub(super) generation: u64,
    pub(super) indices: Vec<usize>,
}

type LibrarySummaryCache =
    std::collections::HashMap<(PathBuf, std::time::SystemTime, u64), SavedWorkspace>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProviderRoute {
    Codex,
    OpenAi,
    Anthropic,
    Gemini,
    Config,
    OpenRouter,
    Remote,
    LocalLlm,
    ColabCli,
    Acp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OpeningKind {
    Task,
    Social,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PathFieldTarget {
    OpenRouterKeyFile,
    PlatformKey,
    AnthropicKeyFile,
    GeminiKeyFile,
    RemoteKeyFile,
    ProviderFile,
    WorkingDirectory,
    StateRoot,
    OpenWorkspace,
}

enum Update {
    Opened {
        op_id: u64,
        result: Result<PathBuf, String>,
    },
    Created {
        op_id: u64,
        result: Result<(PathBuf, Option<String>), String>,
    },
    Models {
        op_id: u64,
        result: Result<Value, String>,
        auto: bool,
    },
    OpenRouterModels {
        op_id: u64,
        result: Result<Value, String>,
    },
    Account {
        op_id: u64,
        result: Result<Value, String>,
    },
    LoginEvent {
        op_id: u64,
        value: Value,
    },
    Codex(helpers::CodexPaths),
    ClonedEnsemble {
        op_id: u64,
        result: Result<Vec<PersonaDraft>, String>,
    },
    CreatorDefaults {
        gemini_workcell: bool,
        vault_entries: BTreeMap<String, ai_personas::neural::vault::VaultSummary>,
    },
    WorkerFailed {
        op_id: u64,
        error: String,
    },
}

struct WorkerGuard {
    op_id: u64,
    tx: mpsc::Sender<Update>,
    ctx: egui::Context,
    label: &'static str,
    disarmed: bool,
}

impl WorkerGuard {
    fn new(
        op_id: u64,
        tx: mpsc::Sender<Update>,
        ctx: egui::Context,
        label: &'static str,
    ) -> Self {
        Self {
            op_id,
            tx,
            ctx,
            label,
            disarmed: false,
        }
    }

    fn finish(mut self, update: Update) {
        self.disarmed = true;
        let _ = self.tx.send(update);
        self.ctx.request_repaint();
    }
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        if !self.disarmed {
            let _ = self.tx.send(Update::WorkerFailed {
                op_id: self.op_id,
                error: format!("{} stopped unexpectedly.", self.label),
            });
            self.ctx.request_repaint();
        }
    }
}

pub struct App {
    signal_close: Arc<AtomicBool>,
    gl: Option<Arc<eframe::glow::Context>>,
    workspace: Option<neural::App>,
    tx: mpsc::Sender<Update>,
    rx: mpsc::Receiver<Update>,
    file_picker: Option<(PathFieldTarget, AsyncFilePicker)>,
    busy: bool,
    active_op_id: u64,
    next_op_id: u64,
    closing: bool,
    cancellable: bool,
    error: Option<String>,
    account: Value,
    login_event: Value,
    cancellation: Cancellation,
    openrouter_cancel: helpers::Cancel,
    state_root: String,
    working_directory: String,
    default_workspace_id: String,
    working_dir_customized: bool,
    state_root_customized: bool,
    existing_root: String,
    operator: String,
    saved: Vec<SavedWorkspace>,
    library_cache: Arc<std::sync::Mutex<LibrarySummaryCache>>,
    library_read: Option<mpsc::Receiver<Vec<SavedWorkspace>>>,
    library_loaded: bool,
    library_gen: u64,
    library_totals: LibraryTotals,
    library_filter_cache: LibraryFilterCache,
    codex: helpers::CodexPaths,
    codex_probed: bool,
    models: Value,
    models_auto_loaded: bool,
    codex_models_hint: Option<String>,
    model: String,
    effort: String,
    provider_file: String,
    provider_route: ProviderRoute,
    platform_key_input: String,
    platform_key: String,
    anthropic_key_input: String,
    anthropic_key_file: String,
    gemini_key_input: String,
    gemini_key_file: String,
    remote_endpoint: String,
    remote_key_input: String,
    remote_key_file: String,
    openrouter_key_input: String,
    openrouter_key_file: String,
    openrouter_models: Value,
    openrouter_free_only: bool,
    openrouter_model_filter: String,
    local_llm: super::local_llm_ui::LocalLlmPanel,
    pending_create_after_local_llm: bool,
    colab: super::colab_ui::ColabPanel,
    acp_agent: String,
    acp_model: String,
    acp_brain_agents: Option<Vec<ai_personas::protocol::acp::AcpAgentDescriptor>>,
    fabric: super::fabric::StudioFabricState,
    enable_gemini_workcell: bool,
    gemini_workcell_user_touched: bool,
    elastic_pools: bool,
    reuse_persona_vault: bool,
    vault_entries: BTreeMap<String, ai_personas::neural::vault::VaultSummary>,
    personas: Vec<PersonaDraft>,
    initial_invitees: BTreeSet<String>,
    invitees_unassigned: bool,
    invitees_customized: bool,
    expanded_persona: Option<usize>,
    show_folder_settings: bool,
    show_opening_invitees: bool,
    opening_kind: OpeningKind,
    initial_brief: String,
    auto_run_brief: bool,
    create_mode: bool,
    was_create_mode: bool,
    local_llm_needs_probe: bool,
    colab_needs_probe: bool,
    library_dark: bool,
    open_path: bool,
    open_path_focus: bool,
    scroll_to_step: Option<usize>,
    restore_desk: Option<restore::Form>,
    library_filter: String,
    library_needs_you: bool,
    library_sort: LibrarySort,
    library_hovered_studio: Option<usize>,
    library_cursor: Option<usize>,
    library_search_focus: bool,
    llm_tracker: super::llm_tracker::TrackerController,
    show_global_tracker: bool,
}

fn onboarding_error(code: auth::onboarding::Code) -> String {
    use auth::onboarding::Code;
    match code {
        Code::CredentialUnavailable => {
            "Codex account credentials are unavailable. Check your Codex executable and account paths, or sign in first.".into()
        }
        Code::CatalogueUnavailable => {
            "Could not load models from Codex. Check your Codex executable and account paths, or enter a model manually.".into()
        }
        Code::CredentialExpired => "Saved credentials have expired. Sign in again.".into(),
        Code::Denied => "Authorization was denied.".into(),
        Code::Cancelled => "Connection cancelled.".into(),
        Code::Timeout => "Connection timed out. Try again.".into(),
        Code::Network => "Network or protocol connection is unavailable.".into(),
        Code::Busy => "Credential store is busy. Try again.".into(),
        other => {
            let mut text = other.to_string().replace('_', " ");
            if let Some(first) = text.get_mut(0..1) {
                first.make_ascii_uppercase();
            }
            format!("{text}.")
        }
    }
}

fn base_directory(variable: &str, fallback: &str) -> PathBuf {
    std::env::var_os(variable)
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            ai_personas::platform::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(fallback)
        })
}

fn field_with_hint(ui: &mut egui::Ui, label: &str, value: &mut String, hint: &str) {
    let p = theme::palette(ui);
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 3.0_f32;
        let title = ui.label(design::semibold(label, theme::BODY_TEXT).color(p.text));
        ui.add(
            egui::TextEdit::singleline(value)
                .font(egui::FontId::proportional(theme::BODY_TEXT))
                .hint_text(hint)
                .desired_width(f32::INFINITY),
        )
        .labelled_by(title.id);
    });
}

fn field(ui: &mut egui::Ui, label: &str, value: &mut String) {
    field_with_hint(ui, label, value, "");
}

struct ModelEffortSpec<'a> {
    model_label: &'a str,
    model_hint: &'a str,
    effort_hint: &'a str,
    quick_levels: &'a [&'a str],
    split_width: f32,
    model_ratio: f32,
}

fn model_and_effort_fields(
    ui: &mut egui::Ui,
    model: &mut String,
    effort: &mut String,
    spec: ModelEffortSpec<'_>,
) {
    let p = theme::palette(ui);
    if ui.available_width() >= spec.split_width {
        let avail = ui.available_width();
        let gap = 12.0_f32;
        let usable = (avail - gap).max(1.0_f32);
        let model_w = (usable * spec.model_ratio).floor();
        let effort_w = (usable - model_w).max(1.0_f32);
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            ui.vertical(|ui| {
                ui.set_width(model_w);
                field_with_hint(ui, spec.model_label, model, spec.model_hint);
            });
            ui.vertical(|ui| {
                ui.set_width(effort_w);
                field_with_hint(ui, "Reasoning effort", effort, spec.effort_hint);
            });
        });
    } else {
        field_with_hint(ui, spec.model_label, model, spec.model_hint);
        ui.add_space(6.0_f32);
        field_with_hint(ui, "Reasoning effort", effort, spec.effort_hint);
    }
    ui.add_space(4.0_f32);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0_f32;
        ui.label(RichText::new("Quick effort:").size(11.5_f32).color(p.muted));
        for &level in spec.quick_levels {
            ui.selectable_value(effort, level.into(), level)
                .on_hover_cursor(egui::CursorIcon::PointingHand);
        }
    });
}

pub(super) fn spawn_file_picker(
    ctx: &egui::Context,
    title: String,
    folder: bool,
) -> AsyncFilePicker {
    let mut picker = AsyncFilePicker::new();
    if folder {
        picker.pick_folder((), ctx, |d| d.set_title(title));
    } else {
        picker.pick_file((), ctx, |d| d.set_title(title));
    }
    picker
}

struct PathFieldSpec<'a> {
    label: &'a str,
    hint: &'a str,
    button_label: &'a str,
    folder: bool,
    target: PathFieldTarget,
}

fn path_field(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    value: &mut String,
    spec: PathFieldSpec<'_>,
    picker_slot: &mut Option<(PathFieldTarget, AsyncFilePicker)>,
) -> bool {
    let p = theme::palette(ui);
    let mut changed = false;
    let picking_this = picker_slot
        .as_ref()
        .is_some_and(|(active, _)| *active == spec.target);
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 3.0_f32;
        let title = ui.label(design::semibold(spec.label, theme::BODY_TEXT).color(p.text));
        let row = egui::vec2(ui.available_width(), ui.spacing().interact_size.y);
        ui.allocate_ui_with_layout(row, egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let btn_label = if picking_this {
                "Choosing…"
            } else {
                spec.button_label
            };
            if ui
                .add_enabled(picker_slot.is_none(), egui::Button::new(btn_label))
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                let picker = spawn_file_picker(ctx, spec.label.to_owned(), spec.folder);
                if picker.is_busy() {
                    *picker_slot = Some((spec.target, picker));
                }
            }
            let width = ui.available_width().max(1.0_f32);
            let size = egui::vec2(width, ui.spacing().interact_size.y);
            if ui
                .add_sized(
                    size,
                    egui::TextEdit::singleline(value)
                        .font(egui::FontId::proportional(theme::BODY_TEXT))
                        .hint_text(spec.hint),
                )
                .labelled_by(title.id)
                .changed()
            {
                changed = true;
            }
        });
    });
    changed
}

/// Canonical 12-axis behavioral inclination profiles matching `design::CANONICAL_AXES`:
/// [exploration, verification, clarification, collaboration, challenge, revision,
///  integration, persistence, initiative, warmth, assertiveness, detail].
fn preset_canonical_axes(name: &str) -> Option<[f32; 12]> {
    if name.eq_ignore_ascii_case(PRESET_SOLIS.name) {
        Some([0.92, 0.34, -0.36, -0.18, 0.78, 0.52, -0.42, 0.82, 0.86, -0.58, 0.48, 0.22])
    } else if name.eq_ignore_ascii_case(PRESET_KESTREL.name) {
        Some([0.36, 0.44, 0.66, 0.88, -0.54, 0.56, 0.90, 0.72, 0.42, 0.82, -0.48, 0.38])
    } else if name.eq_ignore_ascii_case(PRESET_VERITAS.name) {
        Some([0.18, 0.94, 0.36, -0.28, 0.88, 0.48, -0.12, 0.82, 0.42, -0.72, 0.80, 0.62])
    } else if name.eq_ignore_ascii_case(PRESET_LYRA.name) {
        Some([0.90, 0.64, 0.18, -0.16, 0.68, 0.60, 0.26, 0.86, 0.58, -0.26, -0.64, 0.84])
    } else if name.eq_ignore_ascii_case(PRESET_ORION.name) {
        Some([0.90, 0.30, -0.44, -0.48, 0.76, 0.44, -0.54, 0.84, 0.92, -0.62, 0.56, 0.34])
    } else {
        None
    }
}

/// Builds an Optical Astrolabe preview crystal for a launch-wizard persona draft.
/// Built-in temperament seeds map directly to their canonical 12-axis trait profiles;
/// custom personas render the honest geometric seed crystal without synthetic trait peaks.
fn seeded_crystal_spec(
    seed_key: &str,
    profile_text: &str,
    epoch: u64,
) -> design::PersonaSigilSpec {
    let mut spec = design::PersonaSigilSpec::seeded(seed_key);
    spec.epoch = epoch;
    if epoch == 0 {
        spec.housing = design::SigilHousing::Medallion;
        spec.compass_ring = false;
    }
    spec.inclinations = preset_for_profile(profile_text)
        .and_then(|preset| preset_canonical_axes(preset.name));
    spec
}

fn onboarding_card(
    ui: &mut egui::Ui,
    step: &str,
    title: &str,
    subtitle: &str,
    badge: Option<(&str, Color32)>,
    completed: bool,
    contents: impl FnOnce(&mut egui::Ui),
) -> egui::Response {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let is_optional = !completed
        && badge.is_some_and(|(_, color)| color == p.muted);
    let alert_hue = (!completed)
        .then_some(badge)
        .flatten()
        .map(|(_, color)| color)
        .filter(|&color| color == theme::CORAL || color == p.amber || color == theme::ACCENT);
    let accent_hue = if completed {
        theme::GREEN
    } else if let Some(hue) = alert_hue {
        hue
    } else if is_optional {
        p.border
    } else {
        p.accent
    };
    let fill = if completed {
        p.panel
            .lerp_to_gamma(theme::GREEN, if dark { 0.045_f32 } else { 0.032_f32 })
    } else if let Some(hue) = alert_hue {
        p.panel
            .lerp_to_gamma(hue, if dark { 0.055_f32 } else { 0.038_f32 })
    } else {
        p.panel
    };
    let accent_ink = if is_optional {
        p.muted
    } else {
        p.ink_on(accent_hue, fill)
    };
    let border = if completed {
        p.border.lerp_to_gamma(
            if dark { theme::GREEN } else { accent_ink },
            if dark { 0.34_f32 } else { 0.24_f32 },
        )
    } else if let Some(hue) = alert_hue {
        p.border_for(hue)
    } else {
        p.border
    };
    let card = egui::Frame::new()
        .fill(fill)
        .stroke(egui::Stroke::new(1.0_f32, border))
        .corner_radius(10)
        .inner_margin(egui::Margin::symmetric(15, 9))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.scope(|ui| {
                ui.set_min_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 2.0_f32;
                ui.horizontal(|ui| {
                    ui.label(design::caption(step, accent_ink));
                    if let Some((badge_text, badge_color)) = badge {
                        design::action_at_right(ui, |ui| {
                            theme::badge(ui, badge_text, badge_color);
                        });
                    }
                });
                ui.label(design::semibold(title, theme::HEADING_TEXT).color(p.text));
                if !subtitle.is_empty() {
                    ui.add(
                        egui::Label::new(
                            RichText::new(subtitle)
                                .size(theme::SMALL_TEXT)
                                .color(p.muted),
                        )
                        .wrap(),
                    );
                }
            });
            ui.add_space(1.0_f32);
            design::divider_h(ui);
            ui.add_space(2.0_f32);
            contents(ui);
        });
    design::specimen_card_chrome(
        ui.painter(),
        card.response.rect,
        10.0_f32,
        (!is_optional).then_some(accent_hue),
        p,
        dark,
    );
    card.response
}

fn recent_directory() -> PathBuf {
    base_directory("XDG_STATE_HOME", ".local/state").join("ai-personas/recent-workspaces")
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct DesktopPrefs {
    dark: bool,
    #[serde(default)]
    reuse_persona_vault: bool,
}

impl Default for DesktopPrefs {
    fn default() -> Self {
        Self {
            dark: true,
            reuse_persona_vault: false,
        }
    }
}

fn desktop_prefs_path() -> PathBuf {
    base_directory("XDG_STATE_HOME", ".local/state").join("ai-personas/desktop-prefs.json")
}

fn load_desktop_prefs() -> DesktopPrefs {
    let Ok(bytes) = std::fs::read(desktop_prefs_path()) else {
        return DesktopPrefs::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn save_desktop_prefs(prefs: &DesktopPrefs) {
    let path = desktop_prefs_path();
    let Some(parent) = path.parent() else {
        return;
    };
    if ai_personas::platform::create_private_dir_all(parent).is_err() {
        return;
    }
    let Ok(bytes) = serde_json::to_vec_pretty(prefs) else {
        return;
    };
    if let Ok(mut file) = tempfile::Builder::new()
        .prefix(".desktop-prefs-")
        .suffix(".json")
        .tempfile_in(parent)
    {
        if file.write_all(&bytes).is_ok() && file.as_file().sync_all().is_ok() {
            let _ = file.persist(&path);
        }
    }
}

static DESKTOP_PREFS_IO_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn update_desktop_prefs_async(mutate: impl FnOnce(&mut DesktopPrefs) + Send + 'static) {
    let _ = std::thread::Builder::new()
        .name("studio-prefs-save".into())
        .spawn(move || {
            let _guard = DESKTOP_PREFS_IO_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut prefs = load_desktop_prefs();
            mutate(&mut prefs);
            save_desktop_prefs(&prefs);
        });
}

pub(crate) fn save_theme_preference(dark: bool) {
    update_desktop_prefs_async(move |prefs| prefs.dark = dark);
}

fn save_reuse_vault_preference(reuse_persona_vault: bool) {
    update_desktop_prefs_async(move |prefs| prefs.reuse_persona_vault = reuse_persona_vault);
}

fn remember_workspace(root: &std::path::Path) -> std::io::Result<()> {
    let directory = recent_directory();
    ai_personas::platform::create_private_dir_all(&directory)?;
    let path = ai_personas::platform::canonicalize(root)?;
    let id = ai_personas::store::sha256_bytes(&ai_personas::platform::os_str_bytes(
        path.as_os_str(),
    ));
    let mut file = tempfile::NamedTempFile::new_in(&directory)?;
    serde_json::to_writer(file.as_file_mut(), &path)?;
    file.persist(directory.join(format!("{id}.json")))?;
    Ok(())
}

#[derive(Clone)]
pub(super) struct SavedPersona {
    pub(super) id: String,
    pub(super) label: String,
    pub(super) epoch: u64,
    pub(super) accepted_turns: u64,
    pub(super) inclinations: Option<[f32; 12]>,
    pub(super) vad: Option<[f32; 3]>,
}

#[derive(Clone, Default)]
pub(super) struct WorkspacePauseDetail {
    pub(super) active_personas: usize,
    pub(super) paused_personas: usize,
    pub(super) canceled_personas: usize,
    pub(super) paused_works: usize,
    pub(super) canceled_works: usize,
    pub(super) paused_controls: usize,
    pub(super) canceled_controls: usize,
    pub(super) global_state: Option<String>,
    pub(super) admission_state: Option<String>,
    pub(super) workspace_paused: bool,
    pub(super) workspace_canceled: bool,
    pub(super) paused_names: Vec<String>,
    pub(super) canceled_names: Vec<String>,
    pub(super) primary_paused_reason: Option<String>,
    pub(super) primary_canceled_reason: Option<String>,
    pub(super) resolved_from_db: bool,
}

impl WorkspacePauseDetail {
    pub(super) fn fallback(paused_controls: usize, canceled_controls: usize) -> Self {
        Self {
            paused_controls,
            canceled_controls,
            workspace_paused: paused_controls > 0 && canceled_controls == 0,
            workspace_canceled: canceled_controls > 0,
            resolved_from_db: false,
            ..Self::default()
        }
    }
}

#[derive(Clone)]
pub(super) struct SavedWorkspace {
    pub(super) path: PathBuf,
    pub(super) opened: Option<std::time::SystemTime>,
    pub(super) last_activity: Option<std::time::SystemTime>,
    pub(super) people: Vec<SavedPersona>,
    pub(super) interaction_edges: Vec<(usize, usize, u64)>,
    pub(super) tasks: usize,
    pub(super) open_works: usize,
    pub(super) deliveries: usize,
    pub(super) open_human_requests: usize,
    pub(super) paused_controls: usize,
    pub(super) canceled_controls: usize,
    pub(super) pause_detail: WorkspacePauseDetail,
    pub(super) active_brief: Option<String>,
    pub(super) active_brief_is_social: bool,
    pub(super) route_tag: Option<String>,
    pub(super) display_title: String,
    pub(super) promoted_from_state: bool,
    pub(super) is_default_parent: bool,
    pub(super) search_haystack: String,
}

fn workspace_display_title(path: &std::path::Path) -> (String, bool) {
    let basename = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if basename.eq_ignore_ascii_case("state") {
        if let Some(parent_name) = path
            .parent()
            .and_then(|parent| parent.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|name| !name.trim().is_empty())
        {
            return (parent_name, true);
        }
    }
    (basename, false)
}

fn read_library(
    ctx: &egui::Context,
    cache: Arc<std::sync::Mutex<LibrarySummaryCache>>,
) -> mpsc::Receiver<Vec<SavedWorkspace>> {
    let (tx, rx) = mpsc::channel();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let _ = tx.send(saved_workspaces(&cache));
        ctx.request_repaint_of(egui::ViewportId::ROOT);
    });
    rx
}

#[derive(Default)]
struct SavedSummaryData {
    people: Vec<SavedPersona>,
    interaction_edges: Vec<(usize, usize, u64)>,
    tasks: usize,
    open_works: usize,
    deliveries: usize,
    open_human_requests: usize,
    paused_controls: usize,
    canceled_controls: usize,
    pause_detail: WorkspacePauseDetail,
    active_brief: Option<String>,
    active_brief_is_social: bool,
    route_tag: Option<String>,
    last_activity: Option<std::time::SystemTime>,
}

fn default_key_path(filename: &str) -> PathBuf {
    base_directory("XDG_STATE_HOME", ".local/state")
        .join("ai-personas/keys")
        .join(filename)
}

fn default_key_file_if_exists(filename: &str) -> String {
    let path = default_key_path(filename);
    if path.is_file() {
        path.to_string_lossy().into_owned()
    } else {
        String::new()
    }
}

fn resolve_key_file_for_init(
    active: bool,
    pasted_key: Option<String>,
    selected_path: Option<PathBuf>,
    default_path: PathBuf,
    working_directory: &Path,
) -> Result<Option<PathBuf>, String> {
    if !active {
        return Ok(None);
    }
    if let Some(raw_key) = pasted_key {
        let dest = selected_path.unwrap_or(default_path);
        let saved = ai_personas::neural::platform_key::save_private_key_outside(
            &dest,
            &raw_key,
            Some(working_directory),
        )
        .map_err(|e| e.to_string())?;
        Ok(Some(saved))
    } else {
        Ok(selected_path)
    }
}

fn route_tag_from_mode(mode: &str) -> Option<&'static str> {
    match mode.trim() {
        "local_llm" => Some("Local"),
        "colab_cli" => Some("Colab"),
        "chatgpt_oauth" | "siwc_oauth" => Some("Codex"),
        "open_router_api_key" => Some("OpenRouter"),
        "anthropic_api_key" => Some("Anthropic"),
        "gemini_api_key" => Some("Gemini API"),
        "remote_endpoint" => Some("Remote"),
        "platform_api_key" => Some("OpenAI"),
        "open_code_api_key" => Some("OpenCode"),
        "acp" => Some("ACP Harness"),
        other if !other.is_empty() => Some("API"),
        _ => None,
    }
}

fn strip_optional_atx_closing_hashes(s: &str) -> &str {
    let trimmed = s.trim_end_matches([' ', '\t']);
    let without_hashes = trimmed.trim_end_matches('#');
    if without_hashes.len() < trimmed.len()
        && (without_hashes.is_empty()
            || without_hashes
                .chars()
                .next_back()
                .is_some_and(|c| matches!(c, ' ' | '\t')))
    {
        without_hashes.trim_end_matches([' ', '\t'])
    } else {
        trimmed
    }
}

fn ends_with_heading_boundary(s: &str) -> bool {
    let meaningful = s.trim_end_matches(|c: char| {
        c.is_whitespace() || matches!(c, '*' | '_' | '`' | '~')
    });
    meaningful
        .chars()
        .next_back()
        .is_some_and(|c| matches!(c, '.' | '!' | '?' | ':' | ';' | '—' | '–'))
}

fn clean_brief_preview(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized: Cow<'_, str> = if let Some((first_raw, rest)) = trimmed.split_once('\n') {
        let first = first_raw.trim();
        let rest_trimmed = rest.trim_start();
        if !rest_trimmed.is_empty() {
            let hashes = first.bytes().take_while(|&b| b == b'#').count();
            if (1..=6).contains(&hashes)
                && first
                    .as_bytes()
                    .get(hashes)
                    .is_some_and(|&b| b == b' ' || b == b'\t')
            {
                let body = strip_optional_atx_closing_hashes(
                    first[hashes..].trim_start_matches([' ', '\t']),
                );
                if !body.is_empty() && !ends_with_heading_boundary(body) {
                    Cow::Owned(format!("{} {body} —\n{rest}", &first[..hashes]))
                } else {
                    Cow::Borrowed(trimmed)
                }
            } else if let Some((second_raw, after_setext)) = rest.split_once('\n') {
                let second = second_raw.trim();
                let is_setext = !second.is_empty()
                    && (second.bytes().all(|b| b == b'=') || second.bytes().all(|b| b == b'-'));
                if is_setext
                    && !first.is_empty()
                    && !after_setext.trim().is_empty()
                    && !ends_with_heading_boundary(first)
                {
                    Cow::Owned(format!("{first} —\n{after_setext}"))
                } else {
                    Cow::Borrowed(trimmed)
                }
            } else {
                Cow::Borrowed(trimmed)
            }
        } else {
            Cow::Borrowed(trimmed)
        }
    } else {
        Cow::Borrowed(trimmed)
    };
    let cleaned = super::document::excerpt(&normalized, 240);
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn standard_feature_contract() -> &'static ai_personas::persona_model::FeatureContract {
    static CONTRACT: std::sync::OnceLock<ai_personas::persona_model::FeatureContract> =
        std::sync::OnceLock::new();
    CONTRACT.get_or_init(ai_personas::persona_model::FeatureContract::standard)
}

fn eval_axes_12(eval: &ai_personas::persona_model::Evaluation) -> Option<[f32; 12]> {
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
}

fn eval_vad_3(eval: &ai_personas::persona_model::Evaluation) -> Option<[f32; 3]> {
    let read = |key: &str| {
        eval.appraisal
            .features
            .get(key)
            .and_then(|f| f.value)
            .filter(|v| v.is_finite())
            .map(|v| (v as f32).clamp(-1.0_f32, 1.0_f32))
    };
    Some([read("valence")?, read("arousal")?, read("dominance")?])
}

fn query_workspace_pause_detail_on_conn(
    database: &rusqlite::Connection,
) -> rusqlite::Result<WorkspacePauseDetail> {
    let mut paused_controls = 0usize;
    let mut canceled_controls = 0usize;
    let mut global_control: Option<(String, String)> = None;
    let mut admission_control: Option<(String, String)> = None;
    let mut work_controls: std::collections::HashMap<String, (String, String)> =
        std::collections::HashMap::new();
    let mut persona_controls: std::collections::HashMap<String, (String, String)> =
        std::collections::HashMap::new();
    {
        let mut stmt = database.prepare(
            "SELECT scope, state, COALESCE(reason, '')
             FROM controls
             WHERE state IN ('paused', 'canceled') AND scope NOT LIKE 'job:%'
             ORDER BY scope",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (scope, state, reason_raw) = row?;
            let reason = reason_raw.trim().to_owned();
            if state == "canceled" {
                canceled_controls += 1;
            } else {
                paused_controls += 1;
            }
            if scope == "global" {
                global_control = Some((state, reason));
            } else if scope == "admission" {
                admission_control = Some((state, reason));
            } else if let Some(wid) = scope.strip_prefix("work:") {
                if !wid.is_empty() {
                    work_controls.insert(wid.to_owned(), (state, reason));
                }
            } else if let Some(pid) = scope.strip_prefix("persona:") {
                if !pid.is_empty() {
                    persona_controls.insert(pid.to_owned(), (state, reason));
                }
            }
        }
    }

    let mut personas: Vec<(String, String, bool)> = Vec::new();
    {
        let mut stmt = database.prepare(
            "SELECT h.id,
                    COALESCE(NULLIF(json_extract(CAST(o.bytes AS TEXT),'$.label'),''), h.id),
                    CASE
                        WHEN COALESCE(json_extract(CAST(o.bytes AS TEXT),'$.lifecycle'),'') = 'retired'
                          OR COALESCE(json_extract(CAST(o.bytes AS TEXT),'$.retired'), 0) = 1
                        THEN 1 ELSE 0
                    END
             FROM heads h JOIN objects o ON o.digest=h.digest
             WHERE h.kind='persona'
             ORDER BY 2 COLLATE NOCASE, h.id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)? != 0,
            ))
        })?;
        for row in rows {
            personas.push(row?);
        }
    }

    let mut open_works: std::collections::HashSet<String> = std::collections::HashSet::new();
    {
        let mut stmt = database.prepare(
            "SELECT h.id
             FROM heads h JOIN objects o ON o.digest=h.digest
             WHERE h.kind='work'
               AND COALESCE(json_extract(CAST(o.bytes AS TEXT),'$.phase'),'open') != 'dissolved'",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        for row in rows {
            let wid = row?;
            if !wid.is_empty() {
                open_works.insert(wid);
            }
        }
    }

    let mut has_open_part: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut persona_active_works: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    let mut work_active_members: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    if !open_works.is_empty() {
        let mut stmt = database.prepare(
            "SELECT o.bytes
             FROM heads h JOIN objects o ON o.digest=h.digest
             WHERE h.kind='participation'",
        )?;
        let rows = stmt.query_map([], |row| match row.get_ref(0)? {
            rusqlite::types::ValueRef::Blob(b) | rusqlite::types::ValueRef::Text(b) => {
                Ok(b.to_vec())
            }
            _ => Ok(Vec::new()),
        })?;
        for row in rows {
            let bytes = row?;
            let Ok(body) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            let pid = body["persona"].as_str().unwrap_or("");
            let wid = body["work"].as_str().unwrap_or("");
            if pid.is_empty() || wid.is_empty() || !open_works.contains(wid) {
                continue;
            }
            has_open_part.insert(pid.to_owned());
            let closed = body["closed_by_activity"].is_string()
                || body["closed_by_activity"].is_object();
            let departed = body["departure"].is_string() || body["departure"].is_object();
            let declined = body["declined"] == true;
            if closed || departed || declined {
                continue;
            }
            let stopped = matches!(
                body["continuation"]["kind"].as_str(),
                Some("stop" | "stopped")
            ) && body["pending_resume"].is_null();
            if stopped {
                continue;
            }
            let p_works = persona_active_works.entry(pid.to_owned()).or_default();
            if !p_works.iter().any(|w| w == wid) {
                p_works.push(wid.to_owned());
            }
            let w_members = work_active_members.entry(wid.to_owned()).or_default();
            if !w_members.iter().any(|p| p == pid) {
                w_members.push(pid.to_owned());
            }
        }
    }

    fn pick_better_hold<'a>(
        current: Option<(u8, u8, &'a str, &'a str)>,
        scope_rank: u8,
        state: &'a str,
        reason: &'a str,
    ) -> Option<(u8, u8, &'a str, &'a str)> {
        let severity_rank = if state == "canceled" { 0 } else { 1 };
        let candidate = (severity_rank, scope_rank, state, reason);
        match current {
            None => Some(candidate),
            Some(prev) if (candidate.0, candidate.1) < (prev.0, prev.1) => Some(candidate),
            Some(prev) => Some(prev),
        }
    }

    let mut active_personas = 0usize;
    let mut paused_personas = 0usize;
    let mut canceled_personas = 0usize;
    let mut paused_names: Vec<String> = Vec::new();
    let mut canceled_names: Vec<String> = Vec::new();
    let mut persona_state: std::collections::HashMap<String, &'static str> =
        std::collections::HashMap::new();
    let mut primary_paused_reason: Option<String> = global_control
        .as_ref()
        .filter(|(st, r)| st == "paused" && !r.is_empty())
        .map(|(_, r)| r.clone())
        .or_else(|| {
            admission_control
                .as_ref()
                .filter(|(st, r)| st == "paused" && !r.is_empty())
                .map(|(_, r)| r.clone())
        });
    let mut primary_canceled_reason: Option<String> = global_control
        .as_ref()
        .filter(|(st, r)| st == "canceled" && !r.is_empty())
        .map(|(_, r)| r.clone())
        .or_else(|| {
            admission_control
                .as_ref()
                .filter(|(st, r)| st == "canceled" && !r.is_empty())
                .map(|(_, r)| r.clone())
        });

    for (pid, label, retired) in &personas {
        if *retired {
            continue;
        }
        active_personas += 1;
        let active_works = persona_active_works
            .get(pid.as_str())
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if has_open_part.contains(pid.as_str()) && active_works.is_empty() {
            continue;
        }
        let mut best: Option<(u8, u8, &str, &str)> = None;
        if let Some((state, reason)) = persona_controls.get(pid.as_str()) {
            best = pick_better_hold(best, 0, state.as_str(), reason.as_str());
        }
        for wid in active_works {
            if let Some((state, reason)) = work_controls.get(wid.as_str()) {
                best = pick_better_hold(best, 1, state.as_str(), reason.as_str());
            }
        }
        if let Some((state, reason)) = global_control.as_ref() {
            best = pick_better_hold(best, 2, state.as_str(), reason.as_str());
        }
        if let Some((state, reason)) = admission_control.as_ref() {
            best = pick_better_hold(best, 3, state.as_str(), reason.as_str());
        }
        if let Some((_, _, state, reason)) = best {
            if state == "canceled" {
                canceled_personas += 1;
                canceled_names.push(label.clone());
                persona_state.insert(pid.clone(), "canceled");
                if primary_canceled_reason.is_none() && !reason.is_empty() {
                    primary_canceled_reason = Some(reason.to_owned());
                }
            } else {
                paused_personas += 1;
                paused_names.push(label.clone());
                persona_state.insert(pid.clone(), "paused");
                if primary_paused_reason.is_none() && !reason.is_empty() {
                    primary_paused_reason = Some(reason.to_owned());
                }
            }
        }
    }

    let mut paused_works = 0usize;
    let mut canceled_works = 0usize;
    for wid in &open_works {
        let mut best: Option<(u8, u8, &str, &str)> = None;
        if let Some((state, reason)) = work_controls.get(wid.as_str()) {
            best = pick_better_hold(best, 1, state.as_str(), reason.as_str());
        }
        if let Some((state, reason)) = global_control.as_ref() {
            best = pick_better_hold(best, 2, state.as_str(), reason.as_str());
        }
        if let Some((state, reason)) = admission_control.as_ref() {
            best = pick_better_hold(best, 3, state.as_str(), reason.as_str());
        }
        let work_hold = if let Some((_, _, state, _)) = best {
            Some(state)
        } else if let Some(members) = work_active_members.get(wid.as_str()).filter(|m| !m.is_empty())
        {
            let mut all_held = true;
            let mut any_paused = false;
            let mut any_canceled = false;
            for member in members {
                match persona_state.get(member.as_str()).copied() {
                    Some("paused") => any_paused = true,
                    Some("canceled") => any_canceled = true,
                    _ => {
                        all_held = false;
                        break;
                    }
                }
            }
            if all_held && any_paused {
                Some("paused")
            } else if all_held && any_canceled {
                Some("canceled")
            } else {
                None
            }
        } else {
            None
        };
        if let Some(state) = work_hold {
            if state == "canceled" {
                canceled_works += 1;
            } else {
                paused_works += 1;
            }
        }
    }

    let global_state = global_control.map(|(st, _)| st);
    let admission_state = admission_control.map(|(st, _)| st);
    let workspace_canceled = global_state.as_deref() == Some("canceled")
        || admission_state.as_deref() == Some("canceled")
        || (active_personas > 0 && canceled_personas == active_personas);
    let workspace_paused = !workspace_canceled
        && (global_state.as_deref() == Some("paused")
            || admission_state.as_deref() == Some("paused")
            || (active_personas > 0
                && paused_personas + canceled_personas == active_personas
                && paused_personas > 0));

    Ok(WorkspacePauseDetail {
        active_personas,
        paused_personas,
        canceled_personas,
        paused_works,
        canceled_works,
        paused_controls,
        canceled_controls,
        global_state,
        admission_state,
        workspace_paused,
        workspace_canceled,
        paused_names,
        canceled_names,
        primary_paused_reason,
        primary_canceled_reason,
        resolved_from_db: true,
    })
}

fn saved_summary(path: &std::path::Path) -> rusqlite::Result<SavedSummaryData> {
    let database = super::sqlite_ro::open_readonly_db(path)?;
    database.busy_timeout(std::time::Duration::from_millis(80))?;
    let _read_tx = super::sqlite_ro::ReadTxGuard::begin(&database)?;

    // Fast index-only query covered by `invocation_actor_state(actor, state, updated)`.
    let mut turn_counts: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    if let Ok(mut stmt) = database.prepare(
        "SELECT actor, COUNT(*) FROM invocations WHERE state = 'accepted' GROUP BY actor",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?.max(0) as u64,
            ))
        }) {
            for (actor, count) in rows.flatten() {
                turn_counts.insert(actor, count);
            }
        }
    }

    // Latest contextual evaluation digest per persona (bounded to open/recent participation heads).
    let mut eval_by_persona: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    if let Ok(mut stmt) = database.prepare(
        "SELECT COALESCE(json_extract(CAST(o.bytes AS TEXT),'$.persona'), ''),
                COALESCE(json_extract(CAST(o.bytes AS TEXT),'$.last_evaluation'), '')
         FROM heads h JOIN objects o ON o.digest=h.digest
         WHERE h.kind='participation'
           AND json_extract(CAST(o.bytes AS TEXT),'$.last_evaluation') IS NOT NULL
         ORDER BY h.revision DESC",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }) {
            for (pid, eval_digest) in rows.flatten() {
                if !pid.is_empty() && !eval_digest.is_empty() {
                    eval_by_persona.entry(pid).or_insert(eval_digest);
                }
            }
        }
    }

    let mut obj_stmt = database.prepare("SELECT bytes FROM objects WHERE digest = ?1").ok();
    let contract = standard_feature_contract();
    let baseline_appraisal = ai_personas::persona_model::Appraisal::default();

    let mut query = database.prepare(
        "SELECT h.id,
                COALESCE(NULLIF(json_extract(CAST(o.bytes AS TEXT),'$.label'),''), h.id),
                COALESCE(CAST(json_extract(CAST(o.bytes AS TEXT),'$.epoch') AS INTEGER), 0),
                COALESCE(json_extract(CAST(o.bytes AS TEXT),'$.provider.mode'), ''),
                COALESCE(json_extract(CAST(o.bytes AS TEXT),'$.model'), '')
         FROM heads h JOIN objects o ON o.digest=h.digest WHERE h.kind='persona'
         ORDER BY 2 COLLATE NOCASE, h.id",
    )?;
    let mut people = Vec::new();
    let mut route_tag: Option<String> = None;
    let rows = query.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?.max(0) as u64,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
        ))
    })?;
    for row in rows {
        let (id, label, epoch, mode, model_digest) = row?;
        if route_tag.is_none() {
            if let Some(tag) = route_tag_from_mode(&mode) {
                route_tag = Some(tag.to_owned());
            }
        }
        let accepted_turns = turn_counts.get(&id).copied().unwrap_or(0);
        let mut inclinations: Option<[f32; 12]> = None;
        let mut vad: Option<[f32; 3]> = None;
        if let Some(stmt) = obj_stmt.as_mut() {
            if let Some(eval_digest) = eval_by_persona.get(&id) {
                if let Ok(bytes) = stmt.query_row([eval_digest.as_str()], |r| match r.get_ref(0)? {
                    rusqlite::types::ValueRef::Blob(b) | rusqlite::types::ValueRef::Text(b) => {
                        Ok(b.to_vec())
                    }
                    _ => Ok(Vec::new()),
                }) {
                    if let Ok(eval) =
                        serde_json::from_slice::<ai_personas::persona_model::Evaluation>(&bytes)
                    {
                        inclinations = eval_axes_12(&eval);
                        vad = eval_vad_3(&eval);
                    }
                }
            }
            if inclinations.is_none() && !model_digest.is_empty() {
                if let Ok(bytes) =
                    stmt.query_row([model_digest.as_str()], |r| match r.get_ref(0)? {
                        rusqlite::types::ValueRef::Blob(b) | rusqlite::types::ValueRef::Text(b) => {
                            Ok(b.to_vec())
                        }
                        _ => Ok(Vec::new()),
                    })
                {
                    if let Ok(model) =
                        serde_json::from_slice::<ai_personas::persona_model::ModelPackage>(&bytes)
                    {
                        if let Ok(eval) = model.evaluate(contract, &baseline_appraisal) {
                            inclinations = eval_axes_12(&eval);
                        }
                    }
                }
            }
        }
        people.push(SavedPersona {
            id,
            label,
            epoch,
            accepted_turns,
            inclinations,
            vad,
        });
    }
    // Order studio peers in stable alphabetical roster order (egalitarian Voluntary Society).
    people.sort_by(|a, b| {
        a.label
            .to_ascii_lowercase()
            .cmp(&b.label.to_ascii_lowercase())
            .then_with(|| a.id.cmp(&b.id))
    });

    // Bounded indexed lookup for real inter-persona interaction edges (`events_kind_seq`).
    let mut interaction_edges: Vec<(usize, usize, u64)> = Vec::new();
    if people.len() >= 2 {
        let idx_by_id: std::collections::HashMap<&str, usize> = people
            .iter()
            .enumerate()
            .map(|(i, person)| (person.id.as_str(), i))
            .collect();
        let mut edge_counts: std::collections::BTreeMap<(usize, usize), u64> =
            std::collections::BTreeMap::new();
        if let Ok(mut stmt) = database.prepare(
            "SELECT actor, target, COUNT(*) FROM (
                 SELECT actor, target FROM events
                 WHERE kind = 'message'
                 ORDER BY seq DESC
                 LIMIT 250
             )
             WHERE actor != target AND target != '*' AND target != 'user'
             GROUP BY actor, target",
        ) {
            if let Ok(rows) = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?.max(0) as u64,
                ))
            }) {
                for (actor, target, count) in rows.flatten() {
                    if count > 0 {
                        if let (Some(&ia), Some(&ib)) = (
                            idx_by_id.get(actor.as_str()),
                            idx_by_id.get(target.as_str()),
                        ) {
                            if ia != ib {
                                let pair = if ia < ib { (ia, ib) } else { (ib, ia) };
                                *edge_counts.entry(pair).or_default() += count;
                            }
                        }
                    }
                }
            }
        }
        interaction_edges = edge_counts
            .into_iter()
            .map(|((a, b), c)| (a, b, c))
            .collect();
        interaction_edges.sort_by_key(|edge| std::cmp::Reverse(edge.2));
    }

    let tasks = database
        .query_row("SELECT COUNT(*) FROM heads WHERE kind='work'", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap_or(0)
        .max(0) as usize;
    let open_works = database
        .query_row(
            "SELECT COUNT(*) FROM heads h JOIN objects o ON o.digest=h.digest
             WHERE h.kind='work'
               AND COALESCE(json_extract(CAST(o.bytes AS TEXT),'$.phase'),'open') != 'dissolved'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0)
        .max(0) as usize;
    let deliveries = database
        .query_row(
            "SELECT COUNT(*) FROM heads WHERE kind='delivery'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0)
        .max(0) as usize;

    let open_human_requests = database
        .query_row(
            "SELECT COUNT(*) FROM heads h JOIN objects o ON o.digest=h.digest
             WHERE h.kind='human_request'
               AND COALESCE(json_extract(CAST(o.bytes AS TEXT),'$.state'),'') IN ('open','in_progress')",
            [],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0)
        .max(0) as usize;
    let (paused_controls, canceled_controls) = database
        .query_row(
            "SELECT
                 COALESCE(SUM(CASE WHEN state = 'paused' THEN 1 ELSE 0 END), 0),
                 COALESCE(SUM(CASE WHEN state = 'canceled' THEN 1 ELSE 0 END), 0)
             FROM controls
             WHERE state IN ('paused', 'canceled') AND scope NOT LIKE 'job:%'",
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?.max(0) as usize,
                    row.get::<_, i64>(1)?.max(0) as usize,
                ))
            },
        )
        .unwrap_or((0, 0));

    let pause_detail = if paused_controls > 0 || canceled_controls > 0 {
        query_workspace_pause_detail_on_conn(&database)
            .unwrap_or_else(|_| WorkspacePauseDetail::fallback(paused_controls, canceled_controls))
    } else {
        WorkspacePauseDetail::default()
    };

    let (active_brief, active_brief_is_social) = database
        .query_row(
            "SELECT COALESCE(json_extract(CAST(o.bytes AS TEXT),'$.original_need'), ''),
                    COALESCE(json_extract(CAST(o.bytes AS TEXT),'$.kind'), '')
             FROM heads h
             JOIN objects o ON o.digest=h.digest
             LEFT JOIN versions v ON v.kind=h.kind AND v.id=h.id AND v.revision=h.revision
             WHERE h.kind='work'
             ORDER BY
               CASE WHEN COALESCE(json_extract(CAST(o.bytes AS TEXT),'$.phase'),'open') != 'dissolved' THEN 0 ELSE 1 END,
               COALESCE(v.created, 0) DESC,
               h.id DESC
             LIMIT 1",
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .ok()
        .map(|(need, kind)| {
            (
                clean_brief_preview(&need),
                kind.eq_ignore_ascii_case("social"),
            )
        })
        .unwrap_or((None, false));

    // O(log N) indexed activity timestamps (zero full table scans on `events` or `versions`).
    let latest_unix: Option<i64> = database
        .query_row(
            "SELECT MAX(ts) FROM (
                SELECT (SELECT created FROM events ORDER BY seq DESC LIMIT 1) AS ts
                UNION ALL
                SELECT MAX(updated) AS ts FROM invocations
                UNION ALL
                SELECT MAX(updated) AS ts FROM controls
             )",
            [],
            |row| row.get::<_, Option<i64>>(0),
        )
        .ok()
        .flatten()
        .filter(|&ts| ts > 0);
    let last_activity = latest_unix
        .map(|secs| std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs as u64));

    Ok(SavedSummaryData {
        people,
        interaction_edges,
        tasks,
        open_works,
        deliveries,
        open_human_requests,
        paused_controls,
        canceled_controls,
        pause_detail,
        active_brief,
        active_brief_is_social,
        route_tag,
        last_activity,
    })
}

fn db_cache_stamp(root: &Path) -> Option<(std::time::SystemTime, u64)> {
    let db_meta = std::fs::metadata(root.join("neural.sqlite")).ok()?;
    let mut mtime = db_meta.modified().ok()?;
    let mut size = db_meta.len();
    if let Ok(wal_meta) = std::fs::metadata(root.join("neural.sqlite-wal")) {
        if let Ok(wal_mtime) = wal_meta.modified() {
            if wal_mtime > mtime {
                mtime = wal_mtime;
            }
        }
        size = size.saturating_add(wal_meta.len());
    }
    Some((mtime, size))
}

fn build_search_haystack(
    path: &Path,
    people: &[SavedPersona],
    active_brief: Option<&str>,
    route_tag: Option<&str>,
) -> String {
    let mut hay = path.to_string_lossy().to_lowercase();
    for person in people {
        hay.push('\n');
        hay.push_str(&person.label.to_lowercase());
    }
    if let Some(brief) = active_brief {
        hay.push('\n');
        hay.push_str(&brief.to_lowercase());
    }
    if let Some(tag) = route_tag {
        hay.push('\n');
        hay.push_str(&tag.to_lowercase());
    }
    hay
}

fn saved_workspaces(cache: &std::sync::Mutex<LibrarySummaryCache>) -> Vec<SavedWorkspace> {
    let base =
        base_directory("XDG_STATE_HOME", ".local/state").join("ai-personas/editable-workspaces");
    let base_canon = std::fs::canonicalize(&base).unwrap_or_else(|_| base.clone());
    let mut paths = std::collections::BTreeMap::new();
    for root in std::fs::read_dir(&base)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
    {
        if root.join("neural.sqlite").is_file() {
            let modified = std::fs::metadata(&root).and_then(|m| m.modified()).ok();
            paths.insert(std::fs::canonicalize(&root).unwrap_or(root), (modified, None));
        }
    }
    for entry in std::fs::read_dir(recent_directory())
        .into_iter()
        .flatten()
        .flatten()
    {
        if entry.path().extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let Some(path) = std::fs::read(entry.path())
            .ok()
            .and_then(|b| serde_json::from_slice::<PathBuf>(&b).ok())
        else {
            continue;
        };
        if path.join("neural.sqlite").is_file() {
            let opened = entry.metadata().and_then(|m| m.modified()).ok();
            paths.insert(path, (opened, opened));
        }
    }

    let snapshot_cache = cache
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default();
    let mut next_cache: LibrarySummaryCache =
        std::collections::HashMap::with_capacity(paths.len());

    let mut out: Vec<SavedWorkspace> = paths
        .into_iter()
        .map(|(path, (modified, opened))| {
            let database = path.join("neural.sqlite");
            let stamp = db_cache_stamp(&path);
            let db_mtime = stamp.map(|(m, _)| m);
            let cache_key = stamp.map(|(mtime, size)| (path.clone(), mtime, size));

            if let Some(ref key) = cache_key {
                if let Some(mut cached) = snapshot_cache.get(key).cloned() {
                    cached.opened = opened;
                    cached.last_activity = [cached.last_activity, opened, db_mtime, modified]
                        .into_iter()
                        .flatten()
                        .max();
                    next_cache.insert(key.clone(), cached.clone());
                    return cached;
                }
            }

            let summary = saved_summary(&database).unwrap_or_default();
            let last_activity = [summary.last_activity, opened, db_mtime, modified]
                .into_iter()
                .flatten()
                .max();
            let (display_title, promoted_from_state) = workspace_display_title(&path);
            let is_default_parent = !promoted_from_state
                && path
                    .parent()
                    .is_some_and(|parent| parent == base || parent == base_canon);
            let search_haystack = build_search_haystack(
                &path,
                &summary.people,
                summary.active_brief.as_deref(),
                summary.route_tag.as_deref(),
            );
            let ws = SavedWorkspace {
                path,
                opened,
                last_activity,
                people: summary.people,
                interaction_edges: summary.interaction_edges,
                tasks: summary.tasks,
                open_works: summary.open_works,
                deliveries: summary.deliveries,
                open_human_requests: summary.open_human_requests,
                paused_controls: summary.paused_controls,
                canceled_controls: summary.canceled_controls,
                pause_detail: summary.pause_detail,
                active_brief: summary.active_brief,
                active_brief_is_social: summary.active_brief_is_social,
                route_tag: summary.route_tag,
                display_title,
                promoted_from_state,
                is_default_parent,
                search_haystack,
            };
            if let Some(key) = cache_key {
                next_cache.insert(key, ws.clone());
            }
            ws
        })
        .collect();
    if let Ok(mut guard) = cache.lock() {
        *guard = next_cache;
    }
    out.sort_by_key(|ws| std::cmp::Reverse(ws.last_activity.or(ws.opened)));
    out
}

fn normalize_path_for_compare(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let mut normalized = PathBuf::new();
    for comp in abs.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(comp.as_os_str());
                }
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    let mut existing = normalized.as_path();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            return normalized;
        };
        suffix.push(name.to_os_string());
        let Some(parent) = existing.parent() else {
            return normalized;
        };
        existing = parent;
    }
    if let Ok(mut canon) = ai_personas::platform::canonicalize(existing) {
        for part in suffix.into_iter().rev() {
            canon.push(part);
        }
        canon
    } else {
        normalized
    }
}

fn validate_workspace_paths(
    state_root_raw: &str,
    working_dir_raw: &str,
) -> Result<(PathBuf, PathBuf), String> {
    let state_trimmed = state_root_raw.trim();
    if state_trimmed.is_empty() {
        return Err("Enter a workspace state folder path.".into());
    }
    let work_trimmed = working_dir_raw.trim();
    if work_trimmed.is_empty() {
        return Err("Enter a working directory path.".into());
    }
    let root = helpers::expand(&PathBuf::from(state_trimmed));
    let directory = helpers::expand(&PathBuf::from(work_trimmed));
    if root.is_file() {
        return Err("Workspace state path is an existing file. Choose an empty folder.".into());
    }
    if directory.is_file() {
        return Err("Working folder path is an existing file. Choose a folder.".into());
    }
    let norm_root = normalize_path_for_compare(&root);
    let norm_dir = normalize_path_for_compare(&directory);
    if norm_root == norm_dir {
        return Err("Workspace state folder and working folder must be different folders.".into());
    }
    if norm_root.starts_with(&norm_dir) || norm_dir.starts_with(&norm_root) {
        return Err(
            "Workspace state folder and working folder cannot be nested inside each other.".into(),
        );
    }
    Ok((root, directory))
}

fn initial_gemini_workcell_enabled() -> bool {
    ai_personas::fabric::FabricRegistry::open_default()
        .map(|reg| {
            [
                "gemini_web_tasks",
                "gemini_web_chat",
                "gemini_web_notebook",
                "gemini_web_agent",
            ]
            .iter()
            .any(|slug| !reg.is_surface_explicitly_disabled(slug))
        })
        .unwrap_or(true)
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, requested: Option<PathBuf>, operator: String) -> Self {
        design::init_gl_renderer(cc.gl.as_deref());
        // Warm Local LLM hardware detection asynchronously off the UI thread (never block startup).
        ai_personas::local_llm::LocalHardwareProfile::spawn_background_detect();
        let ctx = &cc.egui_ctx;
        theme::install_fonts(ctx);
        egui_extras::install_image_loaders(ctx);
        let prefs = load_desktop_prefs();
        let library_dark = prefs.dark;
        let reuse_persona_vault = prefs.reuse_persona_vault;
        theme::apply(ctx, library_dark, 1.0_f32);
        // Terminal SIGINT/SIGTERM routes through the same graceful pause-and-close
        // path as clicking the window close button (single current-thread runtime, 0Hz idle overhead).
        let signal_close = Arc::new(AtomicBool::new(false));
        {
            let signal_close = Arc::clone(&signal_close);
            let wake_ctx = ctx.clone();
            let _ = std::thread::Builder::new()
                .name("studio-signals".into())
                .spawn(move || {
                    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    else {
                        return;
                    };
                    rt.block_on(async move {
                        #[cfg(unix)]
                        {
                            use tokio::signal::unix::{signal, SignalKind};
                            if let (Ok(mut interrupt), Ok(mut terminate)) = (
                                signal(SignalKind::interrupt()),
                                signal(SignalKind::terminate()),
                            ) {
                                tokio::select! {
                                    _ = interrupt.recv() => {},
                                    _ = terminate.recv() => {},
                                }
                                signal_close.store(true, Ordering::Release);
                                wake_ctx.request_repaint_of(egui::ViewportId::ROOT);
                                let second = tokio::select! {
                                    Some(()) = interrupt.recv() => 130_i32,
                                    Some(()) = terminate.recv() => 143_i32,
                                    else => return,
                                };
                                std::process::exit(second);
                            }
                        }
                        #[cfg(not(unix))]
                        {
                            if tokio::signal::ctrl_c().await.is_ok() {
                                signal_close.store(true, Ordering::Release);
                                wake_ctx.request_repaint_of(egui::ViewportId::ROOT);
                                if tokio::signal::ctrl_c().await.is_ok() {
                                    std::process::exit(130);
                                }
                            }
                        }
                    });
                });
        }
        let (tx, rx) = mpsc::channel();
        let (state_base, data_base) = Self::workspace_base_dirs();
        let (default_workspace_id, name_error) = match helpers::id("workspace") {
            Ok(id) => (id, None),
            Err(err) => ("new-workspace".to_owned(), Some(err)),
        };
        let existing = requested
            .as_ref()
            .filter(|p| p.join("neural.sqlite").is_file())
            .cloned();
        let explicit_new_state = requested.is_some() && existing.is_none();
        let library_cache = Arc::new(std::sync::Mutex::new(LibrarySummaryCache::new()));
        let library_read = (existing.is_none() && !explicit_new_state)
            .then(|| read_library(ctx, Arc::clone(&library_cache)));
        let home_path = ai_personas::platform::home_dir();
        let home = home_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let codex_home = std::env::var("CODEX_HOME").unwrap_or_else(|_| {
            home_path
                .as_ref()
                .map(|p| p.join(".codex").to_string_lossy().into_owned())
                .unwrap_or_else(|| ".codex".to_owned())
        });
        let codex = helpers::CodexPaths {
            executable: String::new(),
            host_home: home,
            codex_home,
        };
        let state_root = requested
            .clone()
            .filter(|_| existing.is_none())
            .unwrap_or_else(|| state_base.join(&default_workspace_id));
        let working = data_base.join(&default_workspace_id);
        let initial_personas = drafts_from_preset(&PRESET_FOUR_DIVERSE);
        let initial_invitees = default_invitees_for_mode(&initial_personas, OpeningKind::Task);
        let local_llm = super::local_llm_ui::LocalLlmPanel::new();
        let colab = super::colab_ui::ColabPanel::new();
        let initial_provider_route = detect_initial_provider_route(&colab, &local_llm);
        let mut app = Self {
            signal_close,
            gl: cc.gl.clone(),
            workspace: None,
            tx,
            rx,
            file_picker: None,
            busy: false,
            active_op_id: 0,
            next_op_id: 0,
            closing: false,
            operator,
            cancellable: false,
            error: name_error,
            account: Value::Null,
            login_event: Value::Null,
            cancellation: Cancellation::default(),
            openrouter_cancel: helpers::cancel(),
            state_root: state_root.to_string_lossy().into_owned(),
            working_directory: working.to_string_lossy().into_owned(),
            default_workspace_id,
            working_dir_customized: false,
            state_root_customized: explicit_new_state,
            existing_root: requested
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            saved: Vec::new(),
            library_cache,
            library_read,
            library_loaded: false,
            library_gen: 0,
            library_totals: LibraryTotals::default(),
            library_filter_cache: LibraryFilterCache::default(),
            codex,
            codex_probed: false,
            models: Value::Null,
            models_auto_loaded: false,
            codex_models_hint: None,
            model: String::new(),
            effort: "high".into(),
            provider_file: String::new(),
            provider_route: initial_provider_route,
            platform_key_input: String::new(),
            platform_key: default_key_file_if_exists("openai.key"),
            anthropic_key_input: String::new(),
            anthropic_key_file: default_key_file_if_exists("anthropic.key"),
            gemini_key_input: String::new(),
            gemini_key_file: default_key_file_if_exists("gemini.key"),
            remote_endpoint: String::new(),
            remote_key_input: String::new(),
            remote_key_file: String::new(),
            openrouter_key_input: String::new(),
            openrouter_key_file: default_key_file_if_exists("openrouter.key"),
            openrouter_models: Value::Null,
            openrouter_free_only: true,
            openrouter_model_filter: String::new(),
            local_llm,
            pending_create_after_local_llm: false,
            colab,
            acp_agent: "auto".into(),
            acp_model: String::new(),
            acp_brain_agents: None,
            fabric: {
                let mut f = super::fabric::StudioFabricState::default();
                if explicit_new_state {
                    f.refresh_async();
                }
                f
            },
            enable_gemini_workcell: true,
            gemini_workcell_user_touched: false,
            elastic_pools: false,
            reuse_persona_vault,
            vault_entries: BTreeMap::new(),
            personas: initial_personas,
            initial_invitees,
            invitees_unassigned: false,
            invitees_customized: false,
            expanded_persona: None,
            show_folder_settings: false,
            show_opening_invitees: false,
            opening_kind: OpeningKind::Task,
            initial_brief: String::new(),
            auto_run_brief: true,
            library_filter: String::new(),
            library_needs_you: false,
            library_sort: LibrarySort::Recent,
            library_hovered_studio: None,
            library_cursor: None,
            library_search_focus: false,
            library_dark,
            open_path: false,
            open_path_focus: false,
            scroll_to_step: None,
            restore_desk: None,
            create_mode: explicit_new_state,
            was_create_mode: explicit_new_state,
            local_llm_needs_probe: explicit_new_state,
            colab_needs_probe: explicit_new_state,
            llm_tracker: super::llm_tracker::TrackerController::new(None, None),
            show_global_tracker: false,
        };
        if let Some(root) = existing {
            app.open(ctx, root);
        } else if explicit_new_state {
            app.refresh_creator_defaults_async(ctx);
        }
        app
    }

    fn begin_op(&mut self, cancellable: bool) -> u64 {
        self.next_op_id = self.next_op_id.wrapping_add(1).max(1);
        self.active_op_id = self.next_op_id;
        self.busy = true;
        self.cancellable = cancellable;
        self.active_op_id
    }

    fn refresh_creator_defaults_async(&self, ctx: &egui::Context) {
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        let _ = std::thread::Builder::new()
            .name("studio-creator-defaults".into())
            .spawn(move || {
                let gemini_workcell = initial_gemini_workcell_enabled();
                let vault_entries = ai_personas::neural::vault::list_summaries();
                let _ = tx.send(Update::CreatorDefaults {
                    gemini_workcell,
                    vault_entries,
                });
                ctx.request_repaint();
            });
    }

    fn begin_new_workspace(&mut self, ctx: &egui::Context) {
        self.show_global_tracker = false;
        self.restore_desk = None;
        self.open_path = false;
        self.create_mode = true;
        self.expanded_persona = None;
        self.show_folder_settings = false;
        self.show_opening_invitees = false;
        self.error = None;
        self.provider_route = detect_initial_provider_route(&self.colab, &self.local_llm);
        self.local_llm_needs_probe = true;
        self.colab_needs_probe = true;
        self.acp_brain_agents = None;
        self.gemini_workcell_user_touched = false;
        self.elastic_pools = false;
        self.refresh_creator_defaults_async(ctx);
        self.fabric.refresh_async();
        self.opening_kind = OpeningKind::Task;
        self.invitees_customized = false;
        self.invitees_unassigned = false;
        self.initial_invitees = default_invitees_for_mode(&self.personas, self.opening_kind);
        self.refresh_default_paths();
        self.ensure_codex_probed(ctx);
    }

    fn sync_initial_invitees(&mut self) {
        let valid_ids = persona_slug_ids(&self.personas);
        let valid_set: BTreeSet<&str> = valid_ids.iter().map(String::as_str).collect();
        self.initial_invitees
            .retain(|id| valid_set.contains(id.as_str()));
        if !self.invitees_unassigned && self.initial_invitees.is_empty() {
            self.initial_invitees = default_invitees_for_mode(&self.personas, self.opening_kind);
        }
    }

    fn invited_and_hallway_names(&self, persona_ids: &[String]) -> (Vec<String>, Vec<String>) {
        let mut invited = Vec::new();
        let mut hallway = Vec::new();
        for (idx, (persona, slug)) in self.personas.iter().zip(persona_ids.iter()).enumerate() {
            let name = persona_display_name(persona, idx);
            if self.initial_invitees.contains(slug.as_str()) {
                invited.push(name);
            } else {
                hallway.push(name);
            }
        }
        (invited, hallway)
    }

    fn workspace_base_dirs() -> (PathBuf, PathBuf) {
        (
            base_directory("XDG_STATE_HOME", ".local/state")
                .join("ai-personas/editable-workspaces"),
            base_directory("XDG_DATA_HOME", ".local/share").join("ai-personas/workspaces"),
        )
    }

    fn sync_auto_workspace_paths(&mut self) {
        if self.working_dir_customized && self.state_root_customized {
            return;
        }
        let (state_base, data_base) = Self::workspace_base_dirs();
        let folder = match slugify_workspace_brief(&self.initial_brief) {
            Some(slug) => unique_workspace_folder_name(
                &state_base,
                &data_base,
                &slug,
                &self.default_workspace_id,
            ),
            None => self.default_workspace_id.clone(),
        };
        if !self.state_root_customized {
            self.state_root = state_base.join(&folder).to_string_lossy().into_owned();
        }
        if !self.working_dir_customized {
            self.working_directory = data_base.join(&folder).to_string_lossy().into_owned();
        }
    }

    fn refresh_default_paths(&mut self) {
        let trimmed_state = self.state_root.trim();
        if !trimmed_state.is_empty() && !helpers::expand(&PathBuf::from(trimmed_state)).exists() {
            self.sync_auto_workspace_paths();
            return;
        }
        self.default_workspace_id = match helpers::id("workspace") {
            Ok(id) => id,
            Err(err) => {
                self.error = Some(err);
                "new-workspace".to_owned()
            }
        };
        self.working_dir_customized = false;
        self.state_root_customized = false;
        self.sync_auto_workspace_paths();
    }

    fn maybe_auto_load_models(&mut self, ctx: &egui::Context) {
        if self.create_mode
            && self.provider_route == ProviderRoute::Codex
            && !self.models_auto_loaded
            && !self.busy
            && self.models.is_null()
            && !self.codex.executable.trim().is_empty()
        {
            let executable = helpers::expand(&PathBuf::from(self.codex.executable.trim()));
            if executable.is_file() {
                self.models_auto_loaded = true;
                self.load_models(ctx, true);
            }
        }
    }

    fn ensure_codex_probed(&mut self, ctx: &egui::Context) {
        if self.codex_probed || !self.codex.executable.trim().is_empty() {
            self.maybe_auto_load_models(ctx);
            return;
        }
        self.codex_probed = true;
        let tx = self.tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            if let Some(paths) = helpers::codex(None) {
                let _ = tx.send(Update::Codex(paths));
                ctx.request_repaint();
            }
        });
    }

    fn open(&mut self, ctx: &egui::Context, root: PathBuf) {
        let op_id = self.begin_op(false);
        self.error = None;
        let guard = WorkerGuard::new(op_id, self.tx.clone(), ctx.clone(), "Opening workspace");
        std::thread::spawn(move || {
            let result = (|| -> Result<PathBuf, String> {
                let root = ai_personas::platform::canonicalize(&root).map_err(|e| e.to_string())?;
                let db = super::sqlite_ro::open_readonly_db(&root.join("neural.sqlite"))
                    .map_err(|e| e.to_string())?;
                let _read_tx =
                    super::sqlite_ro::ReadTxGuard::begin(&db).map_err(|e| e.to_string())?;
                let format: String = db
                    .query_row("SELECT value FROM metadata WHERE key = 'format'", [], |r| {
                        r.get(0)
                    })
                    .map_err(|e| e.to_string())?;
                if format != "neural-runtime-v3" {
                    return Err("unsupported neural runtime format".into());
                }
                Ok(root)
            })();
            guard.finish(Update::Opened { op_id, result });
        });
    }

    fn account_action(&mut self, ctx: &egui::Context, login: Option<bool>) {
        let op_id = self.begin_op(true);
        self.error = None;
        self.login_event = Value::Null;
        self.cancellation.cancel();
        self.cancellation = Cancellation::default();
        let cancel = self.cancellation.clone();
        let c = self.codex.clone();
        let event_tx = self.tx.clone();
        let event_ctx = ctx.clone();
        let guard = WorkerGuard::new(op_id, self.tx.clone(), ctx.clone(), "Account connection");
        std::thread::spawn(move || {
            let result = auth::codex_account(
                c.executable.as_ref(),
                c.host_home.as_ref(),
                c.codex_home.as_ref(),
                login,
                cancel,
                |event| {
                    let _ = event_tx.send(Update::LoginEvent {
                        op_id,
                        value: event,
                    });
                    event_ctx.request_repaint();
                },
            )
            .map_err(|e| format!("Account connection: {}", onboarding_error(e)));
            guard.finish(Update::Account { op_id, result });
        });
    }

    fn load_models(&mut self, ctx: &egui::Context, auto: bool) {
        self.models_auto_loaded = true;
        let op_id = self.begin_op(true);
        if !auto {
            self.error = None;
        }
        self.codex_models_hint = None;
        self.cancellation.cancel();
        self.cancellation = Cancellation::default();
        let cancel = self.cancellation.clone();
        let c = self.codex.clone();
        let guard = WorkerGuard::new(op_id, self.tx.clone(), ctx.clone(), "Model discovery");
        std::thread::spawn(move || {
            let result = auth::catalogue_codex_cancellable(
                c.executable.as_ref(),
                c.host_home.as_ref(),
                c.codex_home.as_ref(),
                cancel,
            )
            .map_err(|e| format!("Model discovery: {}", onboarding_error(e)))
            .and_then(|models| serde_json::to_value(models).map_err(|e| e.to_string()));
            guard.finish(Update::Models {
                op_id,
                result,
                auto,
            });
        });
    }

    fn load_openrouter_models(&mut self, ctx: &egui::Context) {
        let key_direct = self.openrouter_key_input.trim().to_owned();
        let key_path = self.openrouter_key_file.trim().to_owned();
        let key = if !key_direct.is_empty() {
            key_direct
        } else if !key_path.is_empty() {
            match ai_personas::neural::platform_key::read_key_for_mode(
                ai_personas::provider::AccessMode::OpenRouterApiKey,
                &helpers::expand(&PathBuf::from(&key_path)),
            ) {
                Ok(k) => k,
                Err(e) => {
                    self.error = Some(format!("OpenRouter key file: {e}"));
                    return;
                }
            }
        } else {
            self.error = Some("Enter an OpenRouter API key or choose a private key file first.".into());
            return;
        };
        let op_id = self.begin_op(true);
        self.error = None;
        self.cancellation.cancel();
        self.cancellation = Cancellation::default();
        self.openrouter_cancel.store(true, Ordering::Release);
        self.openrouter_cancel = helpers::cancel();
        let cancel = self.openrouter_cancel.clone();
        let guard = WorkerGuard::new(
            op_id,
            self.tx.clone(),
            ctx.clone(),
            "OpenRouter model discovery",
        );
        std::thread::spawn(move || {
            let result = super::providers::catalogue(
                super::providers::ApiProvider::OpenRouter,
                key,
                cancel,
            );
            guard.finish(Update::OpenRouterModels { op_id, result });
        });
    }

    fn create(&mut self, ctx: &egui::Context) {
        let route_is_local_llm = self.provider_route == ProviderRoute::LocalLlm;
        if route_is_local_llm
            && !self.local_llm.is_selected_running()
            && self.local_llm.selected_hf_repo.is_some()
        {
            self.error = None;
            self.pending_create_after_local_llm = true;
            self.local_llm.trigger_pull_and_start(ctx);
            return;
        }
        let route_is_colab = self.provider_route == ProviderRoute::ColabCli;
        if route_is_colab && (self.colab.is_stopping() || self.colab.is_cancelling()) {
            return;
        }
        if route_is_colab {
            self.error = None;
            self.colab.commit_start_detached(ctx);
        }
        self.create_now(ctx, false);
    }

    fn create_now(&mut self, ctx: &egui::Context, local_llm_auto_setup: bool) {
        let (root, directory) = match validate_workspace_paths(&self.state_root, &self.working_directory)
        {
            Ok(paths) => paths,
            Err(err) => {
                self.error = Some(err);
                return;
            }
        };
        let op_id = self.begin_op(false);
        self.error = None;
        let operator = self.operator.trim().to_owned();
        let route_is_openai = self.provider_route == ProviderRoute::OpenAi;
        let route_is_anthropic = self.provider_route == ProviderRoute::Anthropic;
        let route_is_gemini = self.provider_route == ProviderRoute::Gemini;
        let route_is_openrouter = self.provider_route == ProviderRoute::OpenRouter;
        let route_is_remote = self.provider_route == ProviderRoute::Remote;
        let route_is_local_llm = self.provider_route == ProviderRoute::LocalLlm;
        let route_is_colab = self.provider_route == ProviderRoute::ColabCli;
        let route_is_acp = self.provider_route == ProviderRoute::Acp;
        self.sync_initial_invitees();
        let persona_ids = persona_slug_ids(&self.personas);
        let selected_invitees: Vec<String> = persona_ids
            .iter()
            .filter(|id| self.initial_invitees.contains(id.as_str()))
            .cloned()
            .collect();
        let seeds = json!({"personas": self.personas.iter().zip(persona_ids.iter()).map(|(p, id)| {
            let mut obj = json!({"id": id, "label": p.name.trim(), "seed": p.profile});
            let pm = p.model.trim();
            if !route_is_local_llm && !route_is_colab && !route_is_acp && !pm.is_empty() {
                obj["model"] = json!(pm);
            }
            obj
        }).collect::<Vec<_>>()});
        let opening_kind = self.opening_kind;
        let initial_brief = self.initial_brief.trim().to_owned();
        let auto_run_brief = self.auto_run_brief;
        let mut c = self.codex.clone();
        c.executable = c.executable.trim().to_owned();
        c.host_home = c.host_home.trim().to_owned();
        c.codex_home = c.codex_home.trim().to_owned();
        let model = self.model.trim().to_owned();
        let effort = self.effort.trim().to_owned();
        let platform_key_input = route_is_openai
            .then(|| self.platform_key_input.trim().to_owned())
            .filter(|s| !s.is_empty());
        let platform_key_file_selected = route_is_openai
            .then(|| self.platform_key.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(|s| helpers::expand(&PathBuf::from(s)));
        let default_openai_key_path = default_key_path("openai.key");
        let anthropic_key_input = route_is_anthropic
            .then(|| self.anthropic_key_input.trim().to_owned())
            .filter(|s| !s.is_empty());
        let anthropic_key_file_selected = route_is_anthropic
            .then(|| self.anthropic_key_file.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(|s| helpers::expand(&PathBuf::from(s)));
        let default_anthropic_key_path = default_key_path("anthropic.key");
        let gemini_key_input = route_is_gemini
            .then(|| self.gemini_key_input.trim().to_owned())
            .filter(|s| !s.is_empty());
        let gemini_key_file_selected = route_is_gemini
            .then(|| self.gemini_key_file.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(|s| helpers::expand(&PathBuf::from(s)));
        let default_gemini_key_path = default_key_path("gemini.key");
        let openrouter_key_input = route_is_openrouter
            .then(|| self.openrouter_key_input.trim().to_owned())
            .filter(|s| !s.is_empty());
        let openrouter_key_file_selected = route_is_openrouter
            .then(|| self.openrouter_key_file.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(|s| helpers::expand(&PathBuf::from(s)));
        let default_openrouter_key_path = default_key_path("openrouter.key");
        let remote_endpoint_input = route_is_remote
            .then(|| self.remote_endpoint.trim().to_owned())
            .filter(|s| !s.is_empty());
        let remote_key_input = route_is_remote
            .then(|| self.remote_key_input.trim().to_owned())
            .filter(|s| !s.is_empty());
        let remote_key_file_selected = route_is_remote
            .then(|| self.remote_key_file.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(|s| helpers::expand(&PathBuf::from(s)));
        let default_remote_key_path = default_key_path("remote.key");
        let provider = (self.provider_route == ProviderRoute::Config)
            .then(|| helpers::expand(&PathBuf::from(self.provider_file.trim())));
        let local_llm_endpoint = route_is_local_llm
            .then(|| self.local_llm.endpoint_base.trim().to_owned())
            .filter(|s| !s.is_empty());
        let local_llm_hf_repo = route_is_local_llm
            .then(|| self.local_llm.selected_hf_repo.clone())
            .flatten();
        let local_llm_hf_file = route_is_local_llm
            .then(|| self.local_llm.selected_hf_file.clone())
            .flatten();
        let colab_endpoint = route_is_colab
            .then(|| self.colab.endpoint_base().to_owned())
            .filter(|s| !s.is_empty());
        let (colab_gpu, colab_tpu) = if route_is_colab {
            match self.colab.accelerator().cli_flag_pair() {
                Some(("--gpu", v)) => (Some(v.to_owned()), None),
                Some(("--tpu", v)) => (None, Some(v.to_owned())),
                _ => (Some("cpu".to_owned()), None),
            }
        } else {
            (None, None)
        };
        let colab_high_mem = route_is_colab && self.colab.high_mem();
        let colab_no_auto_stop = route_is_colab && !self.colab.auto_stop_on_exit();
        let colab_strict_accelerator = route_is_colab && self.colab.strict_accelerator();
        let colab_engine = route_is_colab.then(|| self.colab.engine().as_str().to_owned());
        let colab_auth = route_is_colab.then(|| self.colab.auth_mode().cli_value().to_owned());
        let colab_session = route_is_colab
            .then(|| self.colab.session_name().map(str::to_owned))
            .flatten();
        let colab_bin = route_is_colab
            .then(|| self.colab.colab_binary().map(str::to_owned))
            .flatten();
        let colab_hf_repo = route_is_colab
            .then(|| self.colab.hf_repo().map(str::to_owned))
            .flatten();
        let colab_hf_file = route_is_colab
            .then(|| self.colab.hf_file().map(str::to_owned))
            .flatten();
        let acp_agent_selected = route_is_acp
            .then(|| self.acp_agent.trim().to_owned())
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
        let acp_model_selected = route_is_acp
            .then(|| self.acp_model.trim().to_owned())
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"));
        let effective_model = if route_is_local_llm {
            self.local_llm.selected_model_id.trim().to_owned()
        } else if route_is_colab {
            self.colab.selected_model_id().to_owned()
        } else if route_is_acp {
            acp_model_selected.unwrap_or_default()
        } else {
            model
        };
        let effective_effort = if route_is_local_llm || route_is_colab || route_is_acp {
            "default".to_owned()
        } else {
            effort
        };
        let enable_gemini_workcell = self.enable_gemini_workcell;
        let reuse_vault = self.reuse_persona_vault;
        let elastic_pools = self.elastic_pools;
        let guard = WorkerGuard::new(op_id, self.tx.clone(), ctx.clone(), "Workspace creation");
        std::thread::spawn(move || {
            let result = (|| -> Result<(PathBuf, Option<String>), String> {
                if let Ok(registry) = ai_personas::fabric::FabricRegistry::open_default() {
                    let _ = ai_personas::fabric::discover_and_enroll_logged_in_subscriptions(
                        &registry,
                    );
                    for slug in [
                        "gemini_web_tasks",
                        "gemini_web_chat",
                        "gemini_web_notebook",
                        "gemini_web_agent",
                    ] {
                        let _ = registry.set_surface_enabled(slug, enable_gemini_workcell);
                    }
                }
                if root.is_file() {
                    return Err(
                        "Workspace state path is an existing file. Choose an empty folder.".into(),
                    );
                }
                if directory.is_file() {
                    return Err(
                        "Working folder path is an existing file. Choose a folder.".into(),
                    );
                }
                if root.exists()
                    && std::fs::read_dir(&root)
                        .map_err(|e| e.to_string())?
                        .next()
                        .is_some()
                {
                    return Err(
                        "Choose an empty workspace state folder, or open its existing workspace."
                            .into(),
                    );
                }
                std::fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
                let platform_key_file = resolve_key_file_for_init(
                    route_is_openai,
                    platform_key_input,
                    platform_key_file_selected,
                    default_openai_key_path,
                    &directory,
                )?;
                let openrouter_key_file = resolve_key_file_for_init(
                    route_is_openrouter,
                    openrouter_key_input,
                    openrouter_key_file_selected,
                    default_openrouter_key_path,
                    &directory,
                )?;
                let anthropic_key_file = resolve_key_file_for_init(
                    route_is_anthropic,
                    anthropic_key_input,
                    anthropic_key_file_selected,
                    default_anthropic_key_path,
                    &directory,
                )?;
                let gemini_key_file = resolve_key_file_for_init(
                    route_is_gemini,
                    gemini_key_input,
                    gemini_key_file_selected,
                    default_gemini_key_path,
                    &directory,
                )?;
                let remote_endpoint = if route_is_remote {
                    let raw = remote_endpoint_input
                        .as_deref()
                        .ok_or_else(|| "Enter a remote endpoint URL.".to_owned())?;
                    Some(
                        ai_personas::provider::capability_probe::normalize_remote_endpoint_base(
                            raw,
                        )?,
                    )
                } else {
                    None
                };
                let remote_key_file = resolve_key_file_for_init(
                    route_is_remote,
                    remote_key_input,
                    remote_key_file_selected,
                    default_remote_key_path,
                    &directory,
                )?;
                let mut file = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
                serde_json::to_writer(file.as_file_mut(), &seeds).map_err(|e| e.to_string())?;
                file.flush().map_err(|e| e.to_string())?;
                let codex = provider.is_none()
                    && platform_key_file.is_none()
                    && openrouter_key_file.is_none()
                    && anthropic_key_file.is_none()
                    && gemini_key_file.is_none()
                    && remote_endpoint.is_none()
                    && !route_is_local_llm
                    && !route_is_colab
                    && !route_is_acp;
                let choose_model = provider.is_none();
                let command = cli::Command::Init {
                    seeds: file.path().into(),
                    working_directory: directory,
                    provider_config: provider,
                    platform_key_file,
                    openrouter_key_file,
                    anthropic_key_file,
                    gemini_key_file,
                    remote_endpoint,
                    remote_key_file,
                    local_llm: route_is_local_llm,
                    local_llm_endpoint,
                    local_llm_hf_repo,
                    local_llm_hf_file,
                    local_llm_auto_setup,
                    colab: route_is_colab,
                    colab_endpoint,
                    colab_gpu,
                    colab_tpu,
                    colab_high_mem,
                    colab_engine,
                    colab_auth,
                    colab_session,
                    colab_bin,
                    colab_hf_repo,
                    colab_hf_file,
                    colab_auto_setup: false,
                    colab_no_auto_stop,
                    colab_strict_accelerator,
                    acp: route_is_acp,
                    acp_agent: acp_agent_selected,
                    codex_executable: codex.then(|| PathBuf::from(c.executable)),
                    host_home: codex.then(|| PathBuf::from(c.host_home)),
                    codex_home: codex.then(|| PathBuf::from(c.codex_home)),
                    model: (choose_model && !(route_is_acp && effective_model.is_empty()))
                        .then_some(effective_model),
                    effort: choose_model.then_some(effective_effort),
                    reuse_vault,
                    elastic_pools,
                    routing_strategy: None,
                    browser_budget_preset: None,
                };
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| e.to_string())?;
                runtime
                    .block_on(cli::execute(&root, &operator, command))
                    .map_err(|e| e.to_string())?;
                let mut auto_work = None;
                let has_opening_activity =
                    opening_kind == OpeningKind::Social || !initial_brief.is_empty();
                if has_opening_activity {
                    let has_invitees = !selected_invitees.is_empty();
                    let activity_command = match opening_kind {
                        OpeningKind::Task => cli::Command::Request {
                            need: initial_brief,
                            from_edition: None,
                            invite: selected_invitees,
                            files: Default::default(),
                        },
                        OpeningKind::Social => cli::Command::Social {
                            topic: initial_brief,
                            invite: selected_invitees,
                            files: Default::default(),
                        },
                    };
                    let value = runtime
                        .block_on(cli::execute(&root, &operator, activity_command))
                        .map_err(|e| e.to_string())?;
                    if auto_run_brief && has_invitees {
                        if let Some(work_id) = value["work"].as_str().filter(|s| !s.is_empty()) {
                            auto_work = Some(work_id.to_owned());
                        }
                    }
                }
                let canonical =
                    ai_personas::platform::canonicalize(&root).map_err(|e| e.to_string())?;
                Ok((canonical, auto_work))
            })();
            guard.finish(Update::Created { op_id, result });
        });
    }

    fn ensure_library_loaded(&mut self, ctx: &egui::Context) {
        if !self.library_loaded && self.library_read.is_none() && self.saved.is_empty() {
            self.library_read = Some(read_library(ctx, Arc::clone(&self.library_cache)));
        }
    }

    fn finish_open(
        &mut self,
        ctx: &egui::Context,
        result: Result<(PathBuf, Option<String>), String>,
        clear_brief: bool,
    ) {
        self.busy = false;
        self.cancellable = false;
        match result {
            Ok((root, auto_work)) => {
                self.restore_desk = None;
                if clear_brief {
                    self.opening_kind = OpeningKind::Task;
                    self.initial_brief.clear();
                    self.platform_key_input.clear();
                    self.anthropic_key_input.clear();
                    self.gemini_key_input.clear();
                    self.remote_key_input.clear();
                    self.openrouter_key_input.clear();
                    self.working_dir_customized = false;
                    self.state_root_customized = false;
                    self.show_folder_settings = false;
                    self.expanded_persona = None;
                    self.invitees_unassigned = false;
                    self.invitees_customized = false;
                    self.initial_invitees.clear();
                    self.sync_initial_invitees();
                    self.refresh_default_paths();
                }
                let remembered = root.clone();
                std::thread::spawn(move || {
                    let _ = remember_workspace(&remembered);
                });
                if self.closing {
                    return;
                }
                let mut app = neural::App::new(ctx, root, self.gl.as_ref(), self.operator.clone());
                if let Some(work) = auto_work {
                    app.start_work_run(ctx, &work);
                }
                self.workspace = Some(app);
            }
            Err(error) => {
                self.error = Some(error);
                if !self.create_mode {
                    self.ensure_library_loaded(ctx);
                }
            }
        }
    }

    pub(super) fn clone_ensemble(&mut self, ctx: &egui::Context, root: PathBuf) {
        let op_id = self.begin_op(false);
        self.error = None;
        let guard = WorkerGuard::new(op_id, self.tx.clone(), ctx.clone(), "Cloning ensemble");
        std::thread::spawn(move || {
            let result = (|| -> Result<Vec<PersonaDraft>, String> {
                let db_path = root.join("neural.sqlite");
                let db = super::sqlite_ro::open_readonly_db(&db_path)
                    .map_err(|e| format!("Could not read workspace database: {e}"))?;
                db.busy_timeout(std::time::Duration::from_millis(250))
                    .map_err(|e| e.to_string())?;
                let _read_tx =
                    super::sqlite_ro::ReadTxGuard::begin(&db).map_err(|e| e.to_string())?;
                let mut stmt = db
                    .prepare(
                        "SELECT COALESCE(NULLIF(json_extract(CAST(o.bytes AS TEXT),'$.label'),''), h.id),
                                COALESCE(json_extract(CAST(o.bytes AS TEXT),'$.seed'), ''),
                                COALESCE(json_extract(CAST(o.bytes AS TEXT),'$.provider.model'), '')
                         FROM heads h JOIN objects o ON o.digest=h.digest
                         WHERE h.kind='persona'
                           AND COALESCE(json_extract(CAST(o.bytes AS TEXT),'$.lifecycle'),'active') != 'retired'
                         ORDER BY 1 COLLATE NOCASE, h.id",
                    )
                    .map_err(|e| e.to_string())?;
                let rows = stmt
                    .query_map([], |row| {
                        Ok(PersonaDraft {
                            name: row.get(0)?,
                            profile: row.get(1)?,
                            model: row.get(2)?,
                        })
                    })
                    .map_err(|e| e.to_string())?;
                let drafts = rows
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(|e| e.to_string())?;
                if drafts.is_empty() {
                    return Err("This workspace has no active personas to clone.".into());
                }
                Ok(drafts)
            })();
            guard.finish(Update::ClonedEnsemble { op_id, result });
        });
    }

    fn drain(&mut self, ctx: &egui::Context) {
        let picker_done = if let Some((target, picker)) = &mut self.file_picker {
            if let Some(((), chosen)) = picker.poll() {
                Some((*target, chosen))
            } else if !picker.is_busy() {
                Some((*target, None))
            } else {
                None
            }
        } else {
            None
        };
        if let Some((target, chosen)) = picker_done {
            self.file_picker = None;
            if let Some(path) = chosen {
                match target {
                    PathFieldTarget::OpenWorkspace => {
                        self.open(ctx, path);
                    }
                    PathFieldTarget::OpenRouterKeyFile => {
                        self.openrouter_key_file = path.display().to_string();
                    }
                    PathFieldTarget::PlatformKey => {
                        self.platform_key = path.display().to_string();
                    }
                    PathFieldTarget::AnthropicKeyFile => {
                        self.anthropic_key_file = path.display().to_string();
                    }
                    PathFieldTarget::GeminiKeyFile => {
                        self.gemini_key_file = path.display().to_string();
                    }
                    PathFieldTarget::RemoteKeyFile => {
                        self.remote_key_file = path.display().to_string();
                    }
                    PathFieldTarget::ProviderFile => {
                        self.provider_file = path.display().to_string();
                    }
                    PathFieldTarget::WorkingDirectory => {
                        self.working_directory = path.display().to_string();
                        self.working_dir_customized =
                            !self.working_directory.trim().is_empty();
                    }
                    PathFieldTarget::StateRoot => {
                        self.state_root = path.display().to_string();
                        self.state_root_customized = !self.state_root.trim().is_empty();
                    }
                }
            }
        }
        while let Ok(update) = self.rx.try_recv() {
            match update {
                Update::LoginEvent { op_id, value } => {
                    if op_id == self.active_op_id {
                        self.login_event = value;
                    }
                }
                Update::Codex(paths) => {
                    if self.codex.executable.trim().is_empty() {
                        self.codex = paths;
                    }
                    self.maybe_auto_load_models(ctx);
                }
                Update::CreatorDefaults {
                    gemini_workcell,
                    vault_entries,
                } => {
                    if !self.gemini_workcell_user_touched {
                        self.enable_gemini_workcell = gemini_workcell;
                    }
                    self.vault_entries = vault_entries;
                }
                Update::Opened { op_id, result } => {
                    if op_id != self.active_op_id {
                        continue;
                    }
                    self.finish_open(ctx, result.map(|root| (root, None)), false);
                }
                Update::Created { op_id, result } => {
                    if op_id != self.active_op_id {
                        continue;
                    }
                    self.finish_open(ctx, result, true);
                }
                Update::Models {
                    op_id,
                    result,
                    auto,
                } => {
                    if op_id != self.active_op_id {
                        continue;
                    }
                    self.busy = false;
                    self.cancellable = false;
                    match result {
                        Ok(value) => {
                            self.models = value;
                            self.codex_models_hint = None;
                        }
                        Err(error) => {
                            if auto {
                                if self.provider_route == ProviderRoute::Codex {
                                    self.codex_models_hint = Some(error);
                                }
                            } else {
                                self.codex_models_hint = None;
                                self.error = Some(error);
                            }
                        }
                    }
                }
                Update::OpenRouterModels { op_id, result } => {
                    if op_id != self.active_op_id {
                        continue;
                    }
                    self.busy = false;
                    self.cancellable = false;
                    match result {
                        Ok(value) => {
                            self.openrouter_models = value;
                            if self.effort.trim().is_empty() || self.effort == "high" {
                                self.effort = "default".into();
                            }
                        }
                        Err(error) => self.error = Some(error),
                    }
                }
                Update::Account { op_id, result } => {
                    if op_id != self.active_op_id {
                        continue;
                    }
                    self.busy = false;
                    self.cancellable = false;
                    self.login_event = Value::Null;
                    match result {
                        Ok(value) => {
                            if value["connected"] == true {
                                self.codex_models_hint = None;
                            }
                            self.account = value;
                        }
                        Err(error) => self.error = Some(error),
                    }
                }
                Update::ClonedEnsemble { op_id, result } => {
                    if op_id != self.active_op_id {
                        continue;
                    }
                    self.busy = false;
                    self.cancellable = false;
                    match result {
                        Ok(drafts) => {
                            self.personas = drafts;
                            self.invitees_unassigned = false;
                            self.invitees_customized = false;
                            self.initial_invitees.clear();
                            self.sync_initial_invitees();
                            self.expanded_persona = None;
                            self.show_folder_settings = false;
                            self.create_mode = true;
                            self.error = None;
                            self.codex_models_hint = None;
                            self.gemini_workcell_user_touched = false;
                            self.refresh_creator_defaults_async(ctx);
                            self.refresh_default_paths();
                            self.ensure_codex_probed(ctx);
                            self.scroll_to_step = Some(0);
                        }
                        Err(error) => self.error = Some(error),
                    }
                }
                Update::WorkerFailed { op_id, error } => {
                    if op_id != self.active_op_id {
                        continue;
                    }
                    self.busy = false;
                    self.cancellable = false;
                    self.login_event = Value::Null;
                    self.error = Some(error);
                }
            }
        }
    }

    fn setup_progress(&self) -> SetupProgress {
        let mut missing: Vec<Cow<'static, str>> = Vec::new();
        let has_operator = !self.operator.trim().is_empty();
        if !has_operator {
            missing.push("your author name".into());
        }
        let has_personas = !self.personas.is_empty();
        let all_named = self
            .personas
            .iter()
            .all(|persona| !persona.name.trim().is_empty());
        let all_seeded = self
            .personas
            .iter()
            .all(|persona| !persona.profile.trim().is_empty());
        if !has_personas {
            missing.push("at least one persona".into());
        } else {
            if !all_named {
                missing.push("every persona's name".into());
            }
            if !all_seeded {
                missing.push("every persona's starting character".into());
            }
        }
        let ensemble_ready = has_operator && has_personas && all_named && all_seeded;

        let connection_ready = match self.provider_route {
            ProviderRoute::OpenAi => {
                let has_key = !self.platform_key_input.trim().is_empty()
                    || !self.platform_key.trim().is_empty();
                if !has_key {
                    missing.push("OpenAI API key".into());
                }
                let missing_model = self.model.trim().is_empty();
                let missing_effort = self.effort.trim().is_empty();
                if missing_model {
                    missing.push("model".into());
                }
                if missing_effort {
                    missing.push("reasoning effort".into());
                }
                has_key && !missing_model && !missing_effort
            }
            ProviderRoute::Anthropic => {
                let has_key = !self.anthropic_key_input.trim().is_empty()
                    || !self.anthropic_key_file.trim().is_empty();
                if !has_key {
                    missing.push("Anthropic API key".into());
                }
                let missing_model = self.model.trim().is_empty();
                let missing_effort = self.effort.trim().is_empty();
                if missing_model {
                    missing.push("model".into());
                }
                if missing_effort {
                    missing.push("reasoning effort".into());
                }
                has_key && !missing_model && !missing_effort
            }
            ProviderRoute::Gemini => {
                let has_key = !self.gemini_key_input.trim().is_empty()
                    || !self.gemini_key_file.trim().is_empty();
                if !has_key {
                    missing.push("Gemini API key".into());
                }
                let missing_model = self.model.trim().is_empty();
                let missing_effort = self.effort.trim().is_empty();
                if missing_model {
                    missing.push("model".into());
                }
                if missing_effort {
                    missing.push("reasoning effort".into());
                }
                has_key && !missing_model && !missing_effort
            }
            ProviderRoute::Remote => {
                let trimmed_ep = self.remote_endpoint.trim();
                let endpoint_ok = if trimmed_ep.is_empty() {
                    missing.push("remote endpoint URL".into());
                    false
                } else {
                    match ai_personas::provider::capability_probe::normalize_remote_endpoint_base(
                        trimmed_ep,
                    ) {
                        Ok(_) => true,
                        Err(err) => {
                            missing.push(err.into());
                            false
                        }
                    }
                };
                let missing_model = self.model.trim().is_empty();
                let missing_effort = self.effort.trim().is_empty();
                if missing_model {
                    missing.push("model".into());
                }
                if missing_effort {
                    missing.push("reasoning effort".into());
                }
                endpoint_ok && !missing_model && !missing_effort
            }
            ProviderRoute::Config => {
                if self.provider_file.trim().is_empty() {
                    missing.push("provider configuration file".into());
                }
                !self.provider_file.trim().is_empty()
            }
            ProviderRoute::OpenRouter => {
                let has_key = !self.openrouter_key_input.trim().is_empty()
                    || !self.openrouter_key_file.trim().is_empty();
                if !has_key {
                    missing.push("OpenRouter API key".into());
                }
                let missing_model = self.model.trim().is_empty();
                let missing_effort = self.effort.trim().is_empty();
                if missing_model {
                    missing.push("model".into());
                }
                if missing_effort {
                    missing.push("reasoning effort".into());
                }
                has_key && !missing_model && !missing_effort
            }
            ProviderRoute::LocalLlm => {
                let has_model = !self.local_llm.selected_model_id.trim().is_empty();
                if !has_model {
                    missing.push("local Hugging Face model".into());
                }
                let endpoint_ok = match ai_personas::local_llm::normalize_loopback_endpoint_base(
                    &self.local_llm.endpoint_base,
                ) {
                    Ok(_) => true,
                    Err(err) => {
                        missing.push(err.into());
                        false
                    }
                };
                if self.local_llm.busy_pulling {
                    missing.push(
                        "Local LLM model download / startup is still in progress".into(),
                    );
                }
                has_model && endpoint_ok && !self.local_llm.busy_pulling
            }
            ProviderRoute::ColabCli => {
                let has_model = !self.colab.selected_model_id().is_empty();
                if !has_model {
                    missing.push("Google Colab model".into());
                }
                let endpoint_ok = match ai_personas::colab_cli::normalize_colab_endpoint_base(
                    self.colab.endpoint_base(),
                ) {
                    Ok(_) => true,
                    Err(err) => {
                        missing.push(err.into());
                        false
                    }
                };
                let colab_action = self.colab.action_required_summary();
                let action_needed = self.colab.has_action_required()
                    || self.colab.has_error()
                    || colab_action.is_some();
                let auth_ok = self.colab.is_selected_running() || self.colab.is_signed_in();
                if let Some(action) = colab_action {
                    missing.push(action.into());
                } else if action_needed {
                    missing.push("Google Colab action required".into());
                } else if !auth_ok {
                    if !self.colab.auth_probed() {
                        missing.push("checking Google Colab CLI auth".into());
                    } else if self.colab.cli_missing() {
                        missing.push("Google Colab CLI installation".into());
                    } else {
                        missing.push("Google Colab sign-in".into());
                    }
                }
                if self.colab.is_cancelling() {
                    missing.push("Google Colab startup cancellation is still in progress".into());
                } else if self.colab.is_stopping() {
                    missing.push("Google Colab VM release is still in progress".into());
                }
                has_model
                    && endpoint_ok
                    && auth_ok
                    && !action_needed
                    && !self.colab.is_stopping()
                    && !self.colab.is_cancelling()
            }
            ProviderRoute::Acp => {
                let model_trimmed = self.acp_model.trim();
                let model_ok = model_trimmed.is_empty()
                    || !model_trimmed
                        .chars()
                        .any(|c| c.is_control() || c.is_whitespace());
                if !model_ok {
                    missing.push("valid ACP model ID (no spaces)".into());
                }
                let agent_ok = match self.acp_brain_agents.as_deref() {
                    Some([]) => {
                        missing.push(
                            "an installed stdio ACP CLI harness (e.g. opencode, antigravity, gemini_cli)"
                                .into(),
                        );
                        false
                    }
                    Some(agents) => {
                        let ag = self.acp_agent.trim();
                        let valid = ag.is_empty()
                            || ag.eq_ignore_ascii_case("auto")
                            || agents.iter().any(|a| a.id.eq_ignore_ascii_case(ag));
                        if !valid {
                            missing.push("an installed ACP harness selection".into());
                        }
                        valid
                    }
                    None => true,
                };
                agent_ok && model_ok
            }
            ProviderRoute::Codex => {
                if self.codex.executable.trim().is_empty() {
                    missing.push("Codex executable".into());
                }
                let missing_model = self.model.trim().is_empty();
                let missing_effort = self.effort.trim().is_empty();
                if missing_model {
                    missing.push("model".into());
                }
                if missing_effort {
                    missing.push("reasoning effort".into());
                }
                !self.codex.executable.trim().is_empty() && !missing_model && !missing_effort
            }
        };

        let has_working = !self.working_directory.trim().is_empty();
        let has_state = !self.state_root.trim().is_empty();
        if !has_working {
            missing.push("working folder".into());
        }
        if !has_state {
            missing.push("workspace state folder".into());
        }
        let workspace_ready = has_working && has_state;

        SetupProgress {
            ensemble_ready,
            connection_ready,
            workspace_ready,
            missing,
        }
    }

    pub(super) fn create_step_strip(&mut self, ctx: &egui::Context, wide: bool) {
        let progress = self.setup_progress();
        let colab_action = (self.provider_route == ProviderRoute::ColabCli)
            .then(|| self.colab.action_required_summary())
            .flatten();
        let colab_needs_action = self.provider_route == ProviderRoute::ColabCli
            && (colab_action.is_some()
                || self.colab.has_action_required()
                || self.colab.has_error());
        let connection_complete = progress.connection_ready && !colab_needs_action;
        let has_opening =
            self.opening_kind == OpeningKind::Social || !self.initial_brief.trim().is_empty();
        let active_step = if !progress.ensemble_ready {
            0usize
        } else if !connection_complete {
            1usize
        } else if !progress.workspace_ready {
            2usize
        } else {
            3usize
        };
        let dark = self.library_dark;
        let p = theme::Palette::new(dark);
        let mut go_back = false;
        let mut clicked_step: Option<usize> = None;

        let strip = egui::TopBottomPanel::top("create-step-strip")
            .min_height(34.0_f32)
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(p.canvas)
                    .inner_margin(egui::Margin::symmetric(if wide { 22 } else { 14 }, 5)),
            )
            .show(ctx, |ui| {
                let avail_w = ui.available_width();
                let width = avail_w.min(1180.0_f32);
                let indent = ((avail_w - width) * 0.5_f32).max(0.0_f32);
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0_f32;
                    if indent > 0.5_f32 {
                        ui.add_space(indent);
                    }
                    ui.allocate_ui_with_layout(
                        egui::vec2(width, 24.0_f32),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0_f32;
                            if ui
                                .add_enabled_ui(!self.busy && !self.closing, |ui| {
                                    theme::ghost_btn(ui, "← Workspaces")
                                })
                                .inner
                                .on_hover_text("Return to your studio folio")
                                .clicked()
                            {
                                go_back = true;
                            }
                            design::divider_v(ui, 16.0_f32);

                            let steps = [
                                (0usize, "01", "Ensemble", progress.ensemble_ready, false),
                                (1usize, "02", "Connection", connection_complete, false),
                                (
                                    2usize,
                                    "03",
                                    if self.opening_kind == OpeningKind::Social {
                                        "Evening Tea"
                                    } else {
                                        "Opening"
                                    },
                                    has_opening && progress.workspace_ready,
                                    !has_opening && progress.workspace_ready,
                                ),
                            ];
                            for (idx, num, label, complete, optional_empty) in steps {
                                if idx > 0 {
                                    ui.label(
                                        RichText::new("·")
                                            .size(12.0_f32)
                                            .color(p.muted_subtle()),
                                    );
                                }
                                let is_active = active_step == idx;
                                let is_alert = idx == 1 && !complete && colab_needs_action;
                                let (dot_rect, _) = ui.allocate_exact_size(
                                    egui::vec2(8.0_f32, 16.0_f32),
                                    egui::Sense::hover(),
                                );
                                let c = dot_rect.center();
                                if complete {
                                    ui.painter().circle_filled(c, 3.1_f32, p.ink(theme::GREEN));
                                } else if is_alert {
                                    ui.painter().circle_filled(
                                        c,
                                        4.2_f32,
                                        theme::CORAL.gamma_multiply(0.24_f32),
                                    );
                                    ui.painter().circle_filled(c, 2.7_f32, p.ink(theme::CORAL));
                                } else if is_active {
                                    ui.painter().circle_filled(
                                        c,
                                        4.2_f32,
                                        p.accent.gamma_multiply(0.24_f32),
                                    );
                                    ui.painter().circle_filled(c, 2.7_f32, p.ink(p.accent));
                                } else {
                                    ui.painter().circle_stroke(
                                        c,
                                        2.8_f32,
                                        egui::Stroke::new(1.1_f32, p.muted.gamma_multiply(0.75_f32)),
                                    );
                                }
                                let text_col = if is_alert {
                                    p.ink(theme::CORAL)
                                } else if is_active {
                                    p.text
                                } else if complete {
                                    p.text.lerp_to_gamma(p.muted, 0.25_f32)
                                } else {
                                    p.muted
                                };
                                let step_label = if optional_empty {
                                    format!("{num} {label} · optional")
                                } else {
                                    format!("{num} {label}")
                                };
                                let rich = if is_active || is_alert {
                                    design::semibold(&step_label, 12.5_f32).color(text_col)
                                } else {
                                    RichText::new(&step_label)
                                        .size(12.5_f32)
                                        .color(text_col)
                                };
                                let hover_tip = if is_alert {
                                    match colab_action.as_deref() {
                                        Some(action) => format!(
                                            "Jump to {num} · {label} — Action needed: {action}"
                                        ),
                                        None => {
                                            format!("Jump to {num} · {label} — Action needed")
                                        }
                                    }
                                } else if optional_empty {
                                    format!("Jump to {num} · {label} (optional first doorway)")
                                } else {
                                    format!("Jump to {num} · {label}")
                                };
                                if ui
                                    .add(
                                        egui::Button::new(rich)
                                            .frame(false)
                                            .wrap_mode(egui::TextWrapMode::Extend),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(hover_tip)
                                    .clicked()
                                {
                                    clicked_step = Some(idx);
                                }
                            }

                            if wide {
                                design::action_at_right(ui, |ui| {
                                    let missing_steps = usize::from(!progress.ensemble_ready)
                                        + usize::from(!connection_complete)
                                        + usize::from(!progress.workspace_ready);
                                    let (status_txt, status_col) = if missing_steps == 0 {
                                        ("Ready to open".to_owned(), p.ink(theme::GREEN))
                                    } else if missing_steps == 1 {
                                        ("1 step left".to_owned(), p.ink(theme::ACCENT))
                                    } else {
                                        (format!("{missing_steps} steps left"), p.ink(theme::ACCENT))
                                    };
                                    ui.label(
                                        RichText::new(status_txt)
                                            .monospace()
                                            .size(11.5_f32)
                                            .color(status_col),
                                    );
                                });
                            }
                        },
                    );
                });
            });

        let sr = strip.response.rect;
        ctx.layer_painter(strip.response.layer_id).line_segment(
            [
                egui::Pos2::new(sr.left(), sr.bottom() - 0.5_f32),
                egui::Pos2::new(sr.right(), sr.bottom() - 0.5_f32),
            ],
            egui::Stroke::new(1.0_f32, p.hairline),
        );

        if go_back {
            self.create_mode = false;
            self.ensure_library_loaded(ctx);
            self.pending_create_after_local_llm = false;
            if self.local_llm.busy_pulling {
                self.local_llm.cancel_pull();
            }
            if self.colab.is_starting() {
                self.colab.cancel_start();
            }
        } else if let Some(idx) = clicked_step {
            self.scroll_to_step = Some(idx);
        }
    }

    fn setup(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if !self.was_create_mode {
            self.was_create_mode = true;
            self.local_llm_needs_probe = true;
            self.colab_needs_probe = true;
        }
        let progress = self.setup_progress();
        if ui.available_width() >= 860.0_f32 {
            let gap = ui.spacing().item_spacing.x;
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing.x = 16.0_f32;
                ui.columns(2, |columns| {
                    columns[0].spacing_mut().item_spacing.x = gap;
                    columns[1].spacing_mut().item_spacing.x = gap;
                    self.setup_people(&mut columns[0], progress.ensemble_ready);
                    columns[0].add_space(5.0_f32);
                    self.setup_brief_and_workspace(&mut columns[0], ctx, &progress);
                    self.setup_connection(&mut columns[1], ctx, progress.connection_ready);
                });
            });
        } else {
            self.setup_people(ui, progress.ensemble_ready);
            ui.add_space(12.0_f32);
            self.setup_connection(ui, ctx, progress.connection_ready);
            ui.add_space(12.0_f32);
            self.setup_brief_and_workspace(ui, ctx, &progress);
        }
    }

    fn create_launch_bar(&mut self, ctx: &egui::Context, wide: bool) {
        self.sync_initial_invitees();
        let progress = self.setup_progress();
        let valid = progress.missing.is_empty();
        let is_social = self.opening_kind == OpeningKind::Social;
        let has_brief = !self.initial_brief.trim().is_empty();
        let has_opening = is_social || has_brief;
        let persona_ids = persona_slug_ids(&self.personas);
        let (invited_names, _) = self.invited_and_hallway_names(&persona_ids);
        let invited_count = invited_names.len();
        let has_invitees = invited_count > 0;
        let primary_label: Cow<'static, str> = match self.opening_kind {
            OpeningKind::Social => {
                if self.auto_run_brief && has_invitees {
                    format!("Create & Start Evening Tea ({invited_count})").into()
                } else if has_invitees {
                    format!("Create & Open Evening Tea ({invited_count})").into()
                } else {
                    "Create & Open Evening Tea".into()
                }
            }
            OpeningKind::Task => {
                if has_brief {
                    if self.auto_run_brief && has_invitees {
                        format!("Create & Start Task ({invited_count})").into()
                    } else if has_invitees {
                        format!("Create & Queue Task ({invited_count})").into()
                    } else {
                        "Create & Queue Task".into()
                    }
                } else {
                    "Create workspace".into()
                }
            }
        };
        let p = theme::Palette::new(self.library_dark);
        let colab_action = (self.provider_route == ProviderRoute::ColabCli)
            .then(|| self.colab.action_required_summary())
            .flatten();
        let colab_needs_action = self.provider_route == ProviderRoute::ColabCli
            && (colab_action.is_some()
                || self.colab.has_action_required()
                || self.colab.has_error());
        let mut launch = false;
        let mut back = false;

        let bar = egui::TopBottomPanel::bottom("create-launch-bar")
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(p.panel)
                    .inner_margin(egui::Margin::symmetric(if wide { 24 } else { 14 }, 8)),
            )
            .show(ctx, |ui| {
                let avail_w = ui.available_width();
                let width = avail_w.min(1180.0_f32);
                let indent = ((avail_w - width) * 0.5_f32).max(0.0_f32);
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0_f32;
                    if indent > 0.5_f32 {
                        ui.add_space(indent);
                    }
                    ui.allocate_ui_with_layout(
                        egui::vec2(width, ui.spacing().interact_size.y.max(theme::CONTROL_H)),
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0_f32;
                            ui.scope(|ui| {
                                ui.spacing_mut().button_padding = egui::vec2(14.0_f32, 5.0_f32);
                                if ui
                                    .add_enabled_ui(!self.busy && !self.closing && valid, |ui| {
                                        theme::primary_btn(ui, primary_label.as_ref())
                                    })
                                    .inner
                                    .on_disabled_hover_text(if self.closing {
                                        "Closing Studio…".to_owned()
                                    } else if self.busy {
                                        "Wait for the current operation to finish.".to_owned()
                                    } else {
                                        format!("Still needed: {}.", progress.missing.join(", "))
                                    })
                                    .clicked()
                                {
                                    launch = true;
                                }
                            });
                            if ui
                                .add_enabled_ui(!self.busy && !self.closing, |ui| {
                                    theme::ghost_btn(ui, "Cancel")
                                })
                                .inner
                                .clicked()
                            {
                                back = true;
                            }
                            ui.with_layout(
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 8.0_f32;
                                    if colab_needs_action {
                                        design::pill_tag(
                                            ui,
                                            "ACTION NEEDED",
                                            theme::CORAL,
                                            true,
                                            true,
                                        );
                                    } else if valid {
                                        design::pill_tag(ui, "READY", theme::GREEN, true, true);
                                    }
                                    // Armed route summary strip with crisp colored persona dots
                                    if !self.personas.is_empty()
                                        && (wide || ui.available_width() >= 200.0_f32)
                                    {
                                        let route_label = match self.provider_route {
                                            ProviderRoute::Codex => {
                                                let m = self.model.trim();
                                                let e = self.effort.trim();
                                                if m.is_empty() {
                                                    "Codex".to_owned()
                                                } else if e.is_empty() {
                                                    format!("Codex: {m}")
                                                } else {
                                                    format!("Codex: {m} ({e})")
                                                }
                                            }
                                            ProviderRoute::OpenAi => {
                                                let m = self.model.trim();
                                                let e = self.effort.trim();
                                                if m.is_empty() {
                                                    "OpenAI API".to_owned()
                                                } else if e.is_empty() {
                                                    format!("OpenAI: {m}")
                                                } else {
                                                    format!("OpenAI: {m} ({e})")
                                                }
                                            }
                                            ProviderRoute::Anthropic => {
                                                let m = self.model.trim();
                                                if m.is_empty() {
                                                    "Anthropic".to_owned()
                                                } else {
                                                    format!("Anthropic: {m}")
                                                }
                                            }
                                            ProviderRoute::Gemini => {
                                                let m = self.model.trim();
                                                if m.is_empty() {
                                                    "Gemini API".to_owned()
                                                } else {
                                                    format!("Gemini API: {m}")
                                                }
                                            }
                                            ProviderRoute::Remote => {
                                                let m = self.model.trim();
                                                if m.is_empty() {
                                                    "Remote".to_owned()
                                                } else {
                                                    format!("Remote: {m}")
                                                }
                                            }
                                            ProviderRoute::OpenRouter => {
                                                let m = self.model.trim();
                                                if m.is_empty() {
                                                    "OpenRouter".to_owned()
                                                } else {
                                                    format!("OpenRouter: {m}")
                                                }
                                            }
                                            ProviderRoute::LocalLlm => {
                                                let m = self.local_llm.selected_model_id.trim();
                                                let accel =
                                                    self.local_llm.hw.accelerator.short_tag();
                                                if m.is_empty() {
                                                    format!("Local LLM ({accel})")
                                                } else {
                                                    let friendly = self
                                                        .local_llm
                                                        .ranked
                                                        .iter()
                                                        .find(|r| r.spec.model_id == m)
                                                        .map(|r| r.spec.display_name.as_str())
                                                        .unwrap_or(m);
                                                    format!("Local LLM ({accel}): {friendly}")
                                                }
                                            }
                                            ProviderRoute::ColabCli => {
                                                let m = self.colab.selected_model_id();
                                                let accel = self
                                                    .colab
                                                    .accelerator()
                                                    .short_label(self.colab.high_mem());
                                                if m.is_empty() {
                                                    format!("Google Colab ({accel})")
                                                } else {
                                                    format!("Google Colab ({accel}): {m}")
                                                }
                                            }
                                            ProviderRoute::Acp => {
                                                let ag = self.acp_agent.trim();
                                                let m = self.acp_model.trim();
                                                let ag_lbl = if ag.is_empty()
                                                    || ag.eq_ignore_ascii_case("auto")
                                                {
                                                    "auto"
                                                } else {
                                                    ag
                                                };
                                                if m.is_empty() || m.eq_ignore_ascii_case("auto") {
                                                    format!("ACP Harness ({ag_lbl})")
                                                } else {
                                                    format!("ACP Harness ({ag_lbl}): {m}")
                                                }
                                            }
                                            ProviderRoute::Config => {
                                                let f = self.provider_file.trim();
                                                if f.is_empty() {
                                                    "Config file".to_owned()
                                                } else {
                                                    let short = std::path::Path::new(f)
                                                        .file_name()
                                                        .map(|n| n.to_string_lossy().into_owned())
                                                        .unwrap_or_else(|| f.to_owned());
                                                    format!("Config: {short}")
                                                }
                                            }
                                        };
                                        let workcell_suffix = match (
                                            self.enable_gemini_workcell,
                                            self.any_acp_workcell_enabled(),
                                        ) {
                                            (true, true) => " + Gemini Tasks & ACP",
                                            (true, false) => " + Gemini Tasks",
                                            (false, true) => " + ACP",
                                            (false, false) => "",
                                        };
                                        let route_label = format!("{route_label}{workcell_suffix}");
                                        let armed_summary = if has_opening {
                                            format!(
                                                "{} studio · {invited_count} invited · {route_label}",
                                                self.personas.len()
                                            )
                                        } else {
                                            let persona_noun = if self.personas.len() == 1 {
                                                "persona"
                                            } else {
                                                "personas"
                                            };
                                            format!(
                                                "{} {persona_noun} · {route_label}",
                                                self.personas.len()
                                            )
                                        };
                                        let max_dots = if wide { 6 } else { 4 };
                                        let shown_dots = self.personas.len().min(max_dots);
                                        let overflow =
                                            self.personas.len().saturating_sub(shown_dots);
                                        let dot_specs: Vec<(Color32, bool)> = persona_ids
                                            .iter()
                                            .take(shown_dots)
                                            .map(|slug| {
                                                (
                                                    neural::persona_color(slug),
                                                    !has_opening
                                                        || self
                                                            .initial_invitees
                                                            .contains(slug.as_str()),
                                                )
                                            })
                                            .collect();
                                        let roster_tip: Vec<(String, Color32, bool)> = self
                                            .personas
                                            .iter()
                                            .zip(persona_ids.iter())
                                            .enumerate()
                                            .map(|(i, (persona, slug))| {
                                                let name = persona_display_name(persona, i);
                                                let invited =
                                                    self.initial_invitees.contains(slug.as_str());
                                                (name, neural::persona_color(slug), invited)
                                            })
                                            .collect();
                                        let route_tip = route_label.clone();

                                        let strip_resp = egui::Frame::new()
                                            .fill(p.field)
                                            .stroke(egui::Stroke::new(0.85_f32, p.border))
                                            .corner_radius(7)
                                            .inner_margin(egui::Margin::symmetric(9, 4))
                                            .show(ui, |ui| {
                                                ui.horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                                    let dots_w =
                                                        (shown_dots as f32 * 9.0_f32).max(8.0_f32);
                                                    let (dots_rect, _) = ui.allocate_exact_size(
                                                        egui::vec2(dots_w, 16.0_f32),
                                                        egui::Sense::hover(),
                                                    );
                                                    let cy = dots_rect.center().y;
                                                    for (i, (col, active)) in
                                                        dot_specs.iter().enumerate()
                                                    {
                                                        let cx = dots_rect.left()
                                                            + 4.0_f32
                                                            + i as f32 * 9.0_f32;
                                                        let c = egui::Pos2::new(cx, cy);
                                                        let ink = p.ink(*col);
                                                        if *active {
                                                            ui.painter().circle_filled(
                                                                c,
                                                                4.2_f32,
                                                                ink.gamma_multiply(0.22_f32),
                                                            );
                                                            ui.painter().circle_filled(
                                                                c,
                                                                2.8_f32,
                                                                ink,
                                                            );
                                                        } else {
                                                            ui.painter().circle_filled(
                                                                c,
                                                                2.4_f32,
                                                                ink.gamma_multiply(0.32_f32),
                                                            );
                                                        }
                                                    }
                                                    if overflow > 0 {
                                                        ui.label(
                                                            design::mono_bold(
                                                                format!("+{overflow}"),
                                                                10.5_f32,
                                                            )
                                                            .color(p.muted),
                                                        );
                                                    }
                                                    ui.add(
                                                        egui::Label::new(
                                                            design::medium(&armed_summary, 12.0_f32)
                                                                .color(p.text),
                                                        )
                                                        .truncate(),
                                                    );
                                                });
                                            })
                                            .response;
                                        strip_resp.on_hover_ui(move |ui| {
                                            let tp = theme::palette(ui);
                                            ui.set_max_width(320.0_f32);
                                            ui.label(
                                                design::mono_bold(&route_tip, 11.5_f32)
                                                    .color(tp.text),
                                            );
                                            ui.add_space(3.0_f32);
                                            ui.horizontal_wrapped(|ui| {
                                                ui.spacing_mut().item_spacing =
                                                    egui::vec2(6.0_f32, 3.0_f32);
                                                for (name, col, invited) in &roster_tip {
                                                    if has_opening {
                                                        if *invited {
                                                            ui.label(
                                                                design::semibold(
                                                                    format!("✓ {name}"),
                                                                    12.0_f32,
                                                                )
                                                                .color(tp.ink(*col)),
                                                            );
                                                        } else {
                                                            ui.label(
                                                                design::medium(name, 12.0_f32)
                                                                    .color(tp.muted),
                                                            );
                                                        }
                                                    } else {
                                                        ui.label(
                                                            design::semibold(name, 12.0_f32)
                                                                .color(tp.ink(*col)),
                                                        );
                                                    }
                                                }
                                            });
                                        });
                                    }
                                    if let Some(action) = colab_action.as_deref() {
                                        let summary = format!("Action needed: {action}");
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&summary)
                                                    .size(12.5_f32)
                                                    .strong()
                                                    .color(p.ink(theme::CORAL)),
                                            )
                                            .truncate(),
                                        )
                                        .on_hover_text(summary);
                                    } else if colab_needs_action {
                                        let summary =
                                            "Action needed: Complete Google Colab setup above";
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(summary)
                                                    .size(12.5_f32)
                                                    .strong()
                                                    .color(p.ink(theme::CORAL)),
                                            )
                                            .truncate(),
                                        )
                                        .on_hover_text(summary);
                                    } else if valid {
                                        let will_auto_start =
                                            has_opening && self.auto_run_brief && has_invitees;
                                        let invited_target = match invited_names.as_slice() {
                                            [single] => single.clone(),
                                            other => format!("{} invited colleagues", other.len()),
                                        };
                                        let ready_copy: Cow<'static, str> = if self.provider_route
                                            == ProviderRoute::ColabCli
                                            && !self.colab.is_selected_running()
                                        {
                                            if will_auto_start {
                                                format!(
                                                    "All steps ready — creates workspace immediately while Google Colab provisions in the background, then starts {invited_target}."
                                                )
                                                .into()
                                            } else {
                                                "All steps ready — creates workspace immediately while Google Colab provisions in the background."
                                                    .into()
                                            }
                                        } else if is_social {
                                            if will_auto_start {
                                                format!(
                                                    "Creates workspace, opens Evening Tea, and starts {invited_target} immediately."
                                                )
                                                .into()
                                            } else {
                                                "Creates workspace and opens Evening Tea (no reasoning calls until colleagues are invited or started)."
                                                    .into()
                                            }
                                        } else if will_auto_start {
                                            format!(
                                                "Creates workspace, issues brief, and starts {invited_target} immediately."
                                            )
                                            .into()
                                        } else if has_brief {
                                            "Creates workspace and queues your opening brief (no reasoning calls yet)."
                                                .into()
                                        } else {
                                            "Ready — creating a workspace makes no reasoning calls."
                                                .into()
                                        };
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(ready_copy.as_ref())
                                                    .size(12.5_f32)
                                                    .color(p.muted),
                                            )
                                            .truncate(),
                                        );
                                    } else {
                                        let summary = format!(
                                            "Still needed: {} →",
                                            progress.missing.join(" · ")
                                        );
                                        let target_step = if !progress.ensemble_ready {
                                            0usize
                                        } else if !progress.connection_ready {
                                            1usize
                                        } else {
                                            2usize
                                        };
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    design::semibold(&summary, 12.5_f32)
                                                        .color(p.ink(theme::ACCENT)),
                                                )
                                                .frame(false)
                                                .truncate(),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text(format!("{summary} (click to jump to step)"))
                                            .clicked()
                                        {
                                            self.scroll_to_step = Some(target_step);
                                        }
                                    }
                                },
                            );
                        },
                    );
                });
            });

        let br = bar.response.rect;
        ctx.layer_painter(bar.response.layer_id).line_segment(
            [
                egui::Pos2::new(br.left(), br.top() + 0.5_f32),
                egui::Pos2::new(br.right(), br.top() + 0.5_f32),
            ],
            egui::Stroke::new(1.0_f32, p.hairline),
        );

        if back {
            self.create_mode = false;
            self.ensure_library_loaded(ctx);
            self.pending_create_after_local_llm = false;
            if self.local_llm.busy_pulling {
                self.local_llm.cancel_pull();
            }
            if self.colab.is_starting() {
                self.colab.cancel_start();
            }
        } else if launch {
            self.create(ctx);
        }
    }

    fn setup_people(&mut self, ui: &mut egui::Ui, ready: bool) {
        let p = theme::palette(ui);
        let count_badge = format!(
            "{} {}",
            self.personas.len(),
            if self.personas.len() == 1 {
                "persona"
            } else {
                "personas"
            }
        );
        let badge_color = if ready {
            theme::GREEN
        } else if self.personas.is_empty() {
            theme::ACCENT
        } else {
            p.accent
        };
        let resp = onboarding_card(
            ui,
            "01 · Ensemble",
            "Starting ensemble",
            "Name the author credit and seed the initial personas for this workspace.",
            Some((count_badge.as_str(), badge_color)),
            ready,
            |ui| self.setup_people_body(ui),
        );
        if self.scroll_to_step == Some(0) {
            self.scroll_to_step = None;
            resp.scroll_to_me(Some(egui::Align::TOP));
        }
    }

    fn setup_people_body(&mut self, ui: &mut egui::Ui) {
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;

        // Compact author credit row with origin attribution cue
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(8.0_f32, 4.0_f32);
            let lbl = ui.label(design::semibold("Author credit", theme::BUTTON_TEXT).color(p.text));
            let edit_w = (ui.available_width() * 0.42_f32).clamp(130.0_f32, 200.0_f32);
            ui.add(
                egui::TextEdit::singleline(&mut self.operator)
                    .font(egui::FontId::proportional(theme::BODY_TEXT))
                    .hint_text("Your name on E0 seed scrolls")
                    .desired_width(edit_w),
            )
            .labelled_by(lbl.id);
            ui.label(
                RichText::new("Attributed on E0 seed · retired at Epoch 1")
                    .size(11.5_f32)
                    .color(p.muted_subtle()),
            );
        });
        if self.operator.trim().is_empty() {
            ui.add_space(2.0_f32);
            ui.label(
                RichText::new("Required to attribute starting profiles.")
                    .size(11.5_f32)
                    .color(p.ink(theme::ACCENT)),
            );
        }

        // Tactile Casting Table Toolbar: Ensemble segmented switcher + single `+ Add persona ▾` menu
        ui.add_space(4.0_f32);
        let mut preset_choice = if matches_preset(&self.personas, &PRESET_FOUR_DIVERSE) {
            EnsemblePresetChoice::FourDiverse
        } else if matches_preset(&self.personas, &PRESET_FIVE_DIVERSE) {
            EnsemblePresetChoice::FiveDiverse
        } else if matches_preset(&self.personas, &PRESET_TWO_PAIR) {
            EnsemblePresetChoice::Pair
        } else if matches_preset(&self.personas, &PRESET_SOLO) {
            EnsemblePresetChoice::Solo
        } else {
            EnsemblePresetChoice::Custom
        };
        let present_presets: [bool; 5] = TEMPERAMENT_PRESETS.map(|preset| {
            self.personas
                .iter()
                .any(|draft| draft.profile.trim() == preset.profile)
        });
        let mut picked_preset_group: Option<EnsemblePresetChoice> = None;
        let mut add_blank = false;
        let mut add_preset: Option<PersonaPreset> = None;

        let show_add_menu = |ui: &mut egui::Ui,
                             add_blank: &mut bool,
                             add_preset: &mut Option<PersonaPreset>| {
            ui.menu_button(
                design::semibold("+ Add persona ▾", 12.5_f32).color(p.text),
                |ui| {
                    egui::Frame::new()
                        .inner_margin(egui::Margin::symmetric(8, 4))
                        .show(ui, |ui| {
                            ui.with_layout(egui::Layout::top_down(egui::Align::LEFT), |ui| {
                                ui.set_min_width(336.0_f32);
                                if ui
                                    .selectable_label(
                                        false,
                                        design::semibold("+ Blank custom persona", 12.5_f32)
                                            .color(p.text),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    *add_blank = true;
                                    ui.close();
                                }
                                ui.label(
                                    RichText::new(
                                        "Start from a clean slate with your own name and seed.",
                                    )
                                    .size(11.0_f32)
                                    .color(p.muted),
                                );
                                ui.add_space(4.0_f32);
                                ui.separator();
                                ui.add_space(3.0_f32);
                                ui.label(design::caption("Built-in temperaments", p.muted));
                                ui.add_space(4.0_f32);
                                for (preset, &present) in
                                    TEMPERAMENT_PRESETS.iter().zip(present_presets.iter())
                                {
                                    let hue =
                                        neural::persona_color(&slugify_persona_name(preset.name));
                                    let ink = p.ink(hue);
                                    let title = if present {
                                        format!("{} · {}  ✓", preset.name, preset.temperament)
                                    } else {
                                        format!("{} · {}", preset.name, preset.temperament)
                                    };
                                    if ui
                                        .selectable_label(
                                            false,
                                            design::semibold(&title, 12.5_f32).color(ink),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .clicked()
                                    {
                                        *add_preset = Some(*preset);
                                        ui.close();
                                    }
                                    ui.label(
                                        RichText::new(preset.traits)
                                            .size(11.0_f32)
                                            .color(p.muted),
                                    );
                                    ui.add_space(3.0_f32);
                                }
                            });
                        });
                },
            )
            .response
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Add a blank custom persona or start from a temperament seed");
        };

        let preset_tabs = [
            (EnsemblePresetChoice::FourDiverse, "4 Diverse", None),
            (EnsemblePresetChoice::FiveDiverse, "5 Diverse", None),
            (EnsemblePresetChoice::Pair, "Pair", None),
            (EnsemblePresetChoice::Solo, "Solo", None),
        ];
        if ui.available_width() >= 470.0_f32 {
            ui.horizontal(|ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    show_add_menu(ui, &mut add_blank, &mut add_preset);
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0_f32;
                        ui.label(design::caption("Ensemble", p.muted));
                        if design::segmented_tabs(
                            ui,
                            "ensemble-preset-tabs",
                            &mut preset_choice,
                            &preset_tabs,
                            Some(theme::ACCENT),
                        ) {
                            picked_preset_group = Some(preset_choice);
                        }
                    });
                });
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(8.0_f32, 6.0_f32);
                ui.label(design::caption("Ensemble", p.muted));
                if design::segmented_tabs(
                    ui,
                    "ensemble-preset-tabs-compact",
                    &mut preset_choice,
                    &preset_tabs,
                    Some(theme::ACCENT),
                ) {
                    picked_preset_group = Some(preset_choice);
                }
                show_add_menu(ui, &mut add_blank, &mut add_preset);
            });
        }

        if let Some(group) = picked_preset_group {
            match group {
                EnsemblePresetChoice::FourDiverse => {
                    self.personas = drafts_from_preset(&PRESET_FOUR_DIVERSE);
                    self.invitees_unassigned = false;
                    self.invitees_customized = false;
                    self.initial_invitees.clear();
                    self.sync_initial_invitees();
                    self.expanded_persona = None;
                }
                EnsemblePresetChoice::FiveDiverse => {
                    self.personas = drafts_from_preset(&PRESET_FIVE_DIVERSE);
                    self.invitees_unassigned = false;
                    self.invitees_customized = false;
                    self.initial_invitees.clear();
                    self.sync_initial_invitees();
                    self.expanded_persona = None;
                }
                EnsemblePresetChoice::Pair => {
                    self.personas = drafts_from_preset(&PRESET_TWO_PAIR);
                    self.invitees_unassigned = false;
                    self.invitees_customized = false;
                    self.initial_invitees.clear();
                    self.sync_initial_invitees();
                    self.expanded_persona = None;
                }
                EnsemblePresetChoice::Solo => {
                    self.personas = drafts_from_preset(&PRESET_SOLO);
                    self.invitees_unassigned = false;
                    self.invitees_customized = false;
                    self.initial_invitees.clear();
                    self.sync_initial_invitees();
                    self.expanded_persona = None;
                }
                EnsemblePresetChoice::Custom => {}
            }
        }
        if add_blank {
            let idx = self.personas.len();
            self.personas.push(PersonaDraft {
                name: format!("Persona {}", idx + 1),
                profile: String::new(),
                model: String::new(),
            });
            self.sync_initial_invitees();
            self.expanded_persona = Some(idx);
        } else if let Some(preset) = add_preset {
            self.personas.push(PersonaDraft {
                name: preset.name.to_owned(),
                profile: preset.profile.to_owned(),
                model: String::new(),
            });
            self.sync_initial_invitees();
        }

        if let Some(exp) = self.expanded_persona {
            if exp >= self.personas.len() {
                self.expanded_persona = None;
            }
        }

        ui.add_space(4.0_f32);
        let persona_ids = persona_slug_ids(&self.personas);
        let mut remove = None;
        let mut toggle_expand: Option<usize> = None;
        let can_remove = self.personas.len() > 1;
        let provider_route = self.provider_route;
        let openrouter_free_only = self.openrouter_free_only;
        let openrouter_models_ref = (provider_route == ProviderRoute::OpenRouter)
            .then(|| self.openrouter_models["models"].as_array())
            .flatten();

        let collapsed_count = self
            .personas
            .len()
            .saturating_sub(usize::from(self.expanded_persona.is_some()));
        let avail_w = ui.available_width();
        let use_two_col = collapsed_count >= 2 && avail_w >= 520.0_f32;
        let col_gap = 6.0_f32;
        let tile_w = ((avail_w - col_gap) * 0.5_f32).floor().max(1.0_f32);
        let expanded_persona = self.expanded_persona;
        let reuse_persona_vault = self.reuse_persona_vault;
        let vault_entries = &self.vault_entries;
        let personas = &mut self.personas;

        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 6.0_f32;
            let mut idx = 0usize;
            while idx < personas.len() {
                let is_expanded = expanded_persona == Some(idx);
                if !use_two_col || is_expanded {
                    render_full_persona_card(
                        ui,
                        idx,
                        &mut personas[idx],
                        &persona_ids[idx],
                        vault_entries.get(persona_ids[idx].as_str()),
                        reuse_persona_vault,
                        is_expanded,
                        can_remove,
                        provider_route,
                        openrouter_free_only,
                        openrouter_models_ref,
                        p,
                        dark,
                        &mut toggle_expand,
                        &mut remove,
                    );
                    idx += 1;
                } else {
                    let right_idx = (idx + 1 < personas.len()
                        && expanded_persona != Some(idx + 1))
                    .then_some(idx + 1);
                    let shows_model = |draft: &PersonaDraft| {
                        !matches!(
                            provider_route,
                            ProviderRoute::LocalLlm | ProviderRoute::ColabCli | ProviderRoute::Acp
                        ) && !draft.model.trim().is_empty()
                    };
                    let row_has_model = shows_model(&personas[idx])
                        || right_idx.is_some_and(|r| shows_model(&personas[r]));
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = col_gap;
                        render_collapsed_persona_tile(
                            ui,
                            idx,
                            &personas[idx],
                            &persona_ids[idx],
                            vault_entries.get(persona_ids[idx].as_str()),
                            reuse_persona_vault,
                            tile_w,
                            row_has_model,
                            can_remove,
                            provider_route,
                            p,
                            dark,
                            &mut toggle_expand,
                            &mut remove,
                        );
                        if let Some(r) = right_idx {
                            render_collapsed_persona_tile(
                                ui,
                                r,
                                &personas[r],
                                &persona_ids[r],
                                vault_entries.get(persona_ids[r].as_str()),
                                reuse_persona_vault,
                                tile_w,
                                row_has_model,
                                can_remove,
                                provider_route,
                                p,
                                dark,
                                &mut toggle_expand,
                                &mut remove,
                            );
                        }
                    });
                    idx += if right_idx.is_some() { 2 } else { 1 };
                }
            }
        });
        ui.add_space(2.0_f32);

        let updated_ids = persona_slug_ids(&self.personas);
        for (old_id, new_id) in persona_ids.iter().zip(updated_ids.iter()) {
            if old_id != new_id && self.initial_invitees.remove(old_id) {
                self.initial_invitees.insert(new_id.clone());
            }
        }
        if let Some(idx) = toggle_expand {
            self.expanded_persona = if self.expanded_persona == Some(idx) {
                None
            } else {
                Some(idx)
            };
        }
        if let Some(i) = remove {
            if self.personas.len() > 1 {
                self.personas.remove(i);
                self.sync_initial_invitees();
                self.expanded_persona = match self.expanded_persona {
                    Some(exp) if exp == i => None,
                    Some(exp) if exp > i => Some(exp - 1),
                    other => other,
                };
            }
        }
        if self.personas.is_empty() {
            ui.label(
                RichText::new("Add at least one persona to initialize this workspace.")
                    .size(12.5_f32)
                    .color(p.ink(theme::ACCENT)),
            );
            ui.add_space(4.0_f32);
        }

        // Compact inline quick-add strip: show only unadded built-in temperament seeds (zero `+ Name ✓` contradiction).
        let unadded_presets: Vec<PersonaPreset> = TEMPERAMENT_PRESETS
            .into_iter()
            .filter(|preset| {
                !self
                    .personas
                    .iter()
                    .any(|draft| draft.profile.trim() == preset.profile)
            })
            .collect();
        if !unadded_presets.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 4.0_f32);
                ui.label(
                    RichText::new("ADD TEMPERAMENT")
                        .monospace()
                        .size(10.5_f32)
                        .extra_letter_spacing(0.6_f32)
                        .color(p.muted),
                );
                for preset in unadded_presets {
                    let slug = slugify_persona_name(preset.name);
                    let hue = neural::persona_color(&slug);
                    let fill = p
                        .panel
                        .lerp_to_gamma(hue, if dark { 0.16_f32 } else { 0.11_f32 });
                    let text_ink = p.ink_on(hue, fill);
                    let stroke_color = p.border.lerp_to_gamma(hue, 0.50_f32);
                    let label = format!("+ {}", preset.name);
                    let btn = egui::Button::new(design::semibold(&label, 11.5_f32).color(text_ink))
                        .fill(fill)
                        .stroke(egui::Stroke::new(1.0_f32, stroke_color))
                        .corner_radius(11)
                        .min_size(egui::vec2(0.0_f32, 22.0_f32));
                    let hover = format!(
                        "Add {} ({}) — {}",
                        preset.name, preset.temperament, preset.traits
                    );
                    if ui
                        .add(btn)
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_ui(move |ui| {
                            let tp = theme::palette(ui);
                            ui.set_max_width(300.0_f32);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&hover).size(12.0_f32).color(tp.text),
                                )
                                .wrap(),
                            );
                        })
                        .clicked()
                    {
                        self.personas.push(PersonaDraft {
                            name: preset.name.to_owned(),
                            profile: preset.profile.to_owned(),
                            model: String::new(),
                        });
                        self.sync_initial_invitees();
                    }
                }
            });
            ui.add_space(1.0_f32);
        }
        // Studio Persona Vault reuse toggle (zero per-frame disk I/O — uses cached `vault_entries`)
        let final_ids = persona_slug_ids(&self.personas);
        let vault_matched_entries: Vec<&ai_personas::neural::vault::VaultSummary> = final_ids
            .iter()
            .filter_map(|id| self.vault_entries.get(id.as_str()))
            .collect();
        let vault_matched = vault_matched_entries.len();
        let vault_total = final_ids.len();
        ui.add_space(2.0_f32);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(7.0_f32, 3.0_f32);
            let cb = ui
                .checkbox(
                    &mut self.reuse_persona_vault,
                    RichText::new("Reuse evolved personas from Studio Vault")
                        .size(theme::SMALL_TEXT)
                        .color(p.text),
                )
                .on_hover_text(
                    "When checked, matching personas initialize from their saved cross-workspace Studio Vault compass model (preserving evolved character epochs) instead of birthing fresh at E1.",
                );
            if cb.changed() {
                save_reuse_vault_preference(self.reuse_persona_vault);
            }
            if vault_matched > 0 {
                let tone = if self.reuse_persona_vault {
                    p.teal
                } else {
                    p.muted
                };
                let tip = vault_matched_entries
                    .iter()
                    .map(|v| format!("{} · E{}", v.label, v.epoch))
                    .collect::<Vec<_>>()
                    .join("\n");
                design::pill_tag(
                    ui,
                    &format!("{vault_matched}/{vault_total} ready"),
                    tone,
                    true,
                    self.reuse_persona_vault,
                )
                .on_hover_text(format!("Matched evolved personas in Studio Vault:\n{tip}"));
            }
        });
        ui.add_space(2.0_f32);

        // Curtain of Birth provenance strip
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0_f32;
            let (dot_r, _) =
                ui.allocate_exact_size(egui::vec2(7.0_f32, 14.0_f32), egui::Sense::hover());
            ui.painter()
                .circle_filled(dot_r.center(), 2.8_f32, p.ink(p.purple));
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Seeds birth private 18→12 compasses (E1) behind a locked curtain — before briefs or peers — then retire.",
                    )
                    .size(11.5_f32)
                    .color(p.muted_subtle()),
                )
                .wrap(),
            );
        });
    }

    fn setup_connection(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, route_ready: bool) {
        let colab_needs_action = self.provider_route == ProviderRoute::ColabCli
            && (self.colab.action_required_summary().is_some()
                || self.colab.has_action_required()
                || self.colab.has_error());
        let card_complete = route_ready && !colab_needs_action;
        let badge = if colab_needs_action {
            ("Action needed", theme::CORAL)
        } else if ((self.provider_route == ProviderRoute::Codex
            && self.account["connected"] == true)
            || (self.provider_route == ProviderRoute::ColabCli
                && self.colab.is_selected_running()))
            && card_complete
        {
            ("Connected", theme::GREEN)
        } else if card_complete {
            ("Configured", theme::GREEN)
        } else if self.provider_route == ProviderRoute::Codex && self.account["connected"] == true {
            ("Choose model", theme::ACCENT)
        } else {
            ("Setup needed", theme::ACCENT)
        };
        let resp = onboarding_card(
            ui,
            "02 · Connection",
            "Shared reasoning engine",
            "One shared model connection for all colleagues — each private compass steers upstream before planning.",
            Some(badge),
            card_complete,
            |ui| self.setup_connection_body(ui, ctx),
        );
        if self.scroll_to_step == Some(1) {
            self.scroll_to_step = None;
            resp.scroll_to_me(Some(egui::Align::TOP));
        }
    }

    fn setup_connection_body(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let prev_route = self.provider_route;
        if design::segmented_tabs(
            ui,
            "create-provider-route",
            &mut self.provider_route,
            &[
                (ProviderRoute::Codex, "Codex", None),
                (ProviderRoute::OpenAi, "OpenAI API", None),
                (ProviderRoute::Anthropic, "Anthropic", None),
                (ProviderRoute::Gemini, "Gemini API", None),
                (ProviderRoute::OpenRouter, "OpenRouter", None),
                (ProviderRoute::Remote, "Custom / Remote", None),
                (ProviderRoute::LocalLlm, "Local LLM", None),
                (ProviderRoute::ColabCli, "Google Colab", None),
                (ProviderRoute::Acp, "ACP Harness", None),
                (ProviderRoute::Config, "Config file", None),
            ],
            Some(theme::ACCENT),
        ) && self.provider_route != prev_route
        {
            self.error = None;
            if self.busy && self.cancellable {
                self.cancellation.cancel();
                self.openrouter_cancel.store(true, Ordering::Release);
            }
            if prev_route == ProviderRoute::LocalLlm && self.local_llm.busy_pulling {
                self.local_llm.cancel_pull();
                self.pending_create_after_local_llm = false;
            }
            if prev_route == ProviderRoute::ColabCli && self.colab.is_starting() {
                self.colab.cancel_start();
            }
            match self.provider_route {
                ProviderRoute::Codex | ProviderRoute::OpenAi => {
                    if self.effort == "default" || self.effort.trim().is_empty() {
                        self.effort = "high".into();
                    }
                    let m = self.model.trim();
                    if m.starts_with("hf/") || m.starts_with("claude-") || m.starts_with("gemini-")
                    {
                        self.model.clear();
                    }
                }
                ProviderRoute::Anthropic => {
                    if self.effort == "high" || self.effort.trim().is_empty() {
                        self.effort = "default".into();
                    }
                    if self.model.trim().is_empty() || !self.model.trim().starts_with("claude-") {
                        self.model = "claude-sonnet-4-5".into();
                    }
                }
                ProviderRoute::Gemini => {
                    if self.effort == "high" || self.effort.trim().is_empty() {
                        self.effort = "default".into();
                    }
                    if self.model.trim().is_empty() || !self.model.trim().starts_with("gemini-") {
                        self.model = "gemini-2.5-flash".into();
                    }
                }
                ProviderRoute::OpenRouter => {
                    if self.effort == "high" || self.effort.trim().is_empty() {
                        self.effort = "default".into();
                    }
                    let m = self.model.trim();
                    if m.starts_with("hf/") || m.starts_with("claude-") || m.starts_with("gemini-")
                    {
                        self.model.clear();
                    }
                }
                ProviderRoute::Remote => {
                    if self.effort == "high" || self.effort.trim().is_empty() {
                        self.effort = "default".into();
                    }
                    let m = self.model.trim();
                    if m.starts_with("hf/") || m.starts_with("claude-") || m.starts_with("gemini-")
                    {
                        self.model.clear();
                    }
                }
                ProviderRoute::Acp => {
                    self.acp_brain_agents =
                        Some(ai_personas::provider::acp::list_installed_acp_brain_agents());
                }
                ProviderRoute::Config | ProviderRoute::LocalLlm | ProviderRoute::ColabCli => {}
            }
        }
        ui.add_space(8.0_f32);
        self.setup_workcell_delegation_card(ui);
        ui.add_space(8.0_f32);
        match self.provider_route {
            ProviderRoute::ColabCli => {
                if self.colab_needs_probe {
                    self.colab_needs_probe = false;
                    if !self.colab.is_starting() && self.colab.auth_probed() {
                        self.colab.reset_probe();
                        self.colab.trigger_refresh_all(ctx);
                    }
                }
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Run open-weight models on Google Colab GPUs and TPUs (T4, L4, G4, A100, H100, v5e1, v6e1) through the official Colab CLI and a local loopback bridge.",
                        )
                        .size(12.5_f32)
                        .color(p.muted),
                    )
                    .wrap(),
                );
                ui.add_space(6.0_f32);
                let _ = self.colab.show(
                    ui,
                    ctx,
                    !self.busy && !self.closing,
                    Some(280.0_f32),
                    true,
                );
            }
            ProviderRoute::LocalLlm => {
                if self.local_llm_needs_probe {
                    self.local_llm_needs_probe = false;
                    if !self.local_llm.busy_pulling {
                        self.local_llm.server_status = None;
                        self.local_llm.trigger_probe(ctx);
                    }
                }
                ui.add(
                    egui::Label::new(
                        RichText::new("Local Hugging Face GGUF models via llama.cpp (auto GPU/CPU).")
                            .size(12.0_f32)
                            .color(p.muted),
                    )
                    .wrap(),
                );
                ui.add_space(5.0_f32);
                // Bound gallery scroll inside its card so the left Ensemble column stays balanced.
                let _ = self.local_llm.show(
                    ui,
                    ctx,
                    !self.busy && !self.closing,
                    Some(340.0_f32),
                    true,
                );
            }
            ProviderRoute::OpenRouter => {
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Connect directly to OpenRouter's Responses API. Paste an API key (saved privately with 0600 permissions outside the workspace) or select an existing key file.",
                        )
                        .size(12.5_f32)
                        .color(p.muted),
                    )
                    .wrap(),
                );
                ui.add_space(6.0_f32);
                let key_lbl = ui.label(
                    design::semibold("OpenRouter API key", theme::BUTTON_TEXT).color(p.text),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.openrouter_key_input)
                        .font(egui::FontId::proportional(theme::BODY_TEXT))
                        .password(true)
                        .hint_text("sk-or-v1-… (or leave blank to use the key file below)")
                        .desired_width(f32::INFINITY),
                )
                .labelled_by(key_lbl.id);
                ui.add_space(6.0_f32);
                path_field(
                    ui,
                    ctx,
                    &mut self.openrouter_key_file,
                    PathFieldSpec {
                        label: "Private key file (optional / saved destination)",
                        hint: "~/.local/state/ai-personas/keys/openrouter.key",
                        button_label: "Choose key file…",
                        folder: false,
                        target: PathFieldTarget::OpenRouterKeyFile,
                    },
                    &mut self.file_picker,
                );
                ui.add_space(8.0_f32);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .button("Load OpenRouter models")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        self.load_openrouter_models(ctx);
                    }
                    ui.checkbox(&mut self.openrouter_free_only, "Free models only");
                    if let Some(models) = self.openrouter_models["models"].as_array() {
                        let free_count = models.iter().filter(|m| m["is_free"] == true).count();
                        ui.label(
                            RichText::new(format!(
                                "{} total · {} free",
                                models.len(),
                                free_count
                            ))
                            .size(12.0_f32)
                            .color(p.muted),
                        );
                    }
                });
                if let Some(models) = self.openrouter_models["models"]
                    .as_array()
                    .filter(|m| !m.is_empty())
                {
                    ui.add_space(6.0_f32);
                    design::search_field(
                        ui,
                        &mut self.openrouter_model_filter,
                        "Filter models by provider or name…",
                        "openrouter-model-filter",
                    );
                    let needle = self.openrouter_model_filter.trim().to_ascii_lowercase();
                    let filtered: Vec<&Value> = models
                        .iter()
                        .filter(|m| !self.openrouter_free_only || m["is_free"] == true)
                        .filter(|m| {
                            needle.is_empty()
                                || m["slug"]
                                    .as_str()
                                    .unwrap_or("")
                                    .to_ascii_lowercase()
                                    .contains(&needle)
                                || m["display_name"]
                                    .as_str()
                                    .unwrap_or("")
                                    .to_ascii_lowercase()
                                    .contains(&needle)
                        })
                        .collect();
                    ui.add_space(6.0_f32);
                    let selected_label = if self.model.trim().is_empty() {
                        format!("Choose a model ({} shown)", filtered.len())
                    } else {
                        self.model.trim().to_owned()
                    };
                    egui::ComboBox::from_id_salt("openrouter-default-model")
                        .selected_text(selected_label)
                        .width(ui.available_width().min(480.0_f32))
                        .show_ui(ui, |ui| {
                            for choice in &filtered {
                                if let Some(slug) = choice["slug"].as_str() {
                                    let name = choice["display_name"].as_str().unwrap_or(slug);
                                    let ctx_k = choice["context_length"]
                                        .as_u64()
                                        .map(|c| format!(" · {}k", c / 1000))
                                        .unwrap_or_default();
                                    let tag = if choice["is_free"] == true {
                                        "[FREE] "
                                    } else {
                                        ""
                                    };
                                    let label = format!("{tag}{slug} ({name}{ctx_k})");
                                    if ui
                                        .selectable_value(&mut self.model, slug.to_owned(), label)
                                        .changed()
                                        && self.effort.trim().is_empty()
                                    {
                                        self.effort = "default".into();
                                    }
                                }
                            }
                        });
                }
                ui.add_space(8.0_f32);
                model_and_effort_fields(
                    ui,
                    &mut self.model,
                    &mut self.effort,
                    ModelEffortSpec {
                        model_label: "Default model slug",
                        model_hint: "e.g. anthropic/claude-sonnet-4.5",
                        effort_hint: "default, low, medium, high",
                        quick_levels: &["default", "low", "medium", "high"],
                        split_width: 450.0_f32,
                        model_ratio: 0.58_f32,
                    },
                );
            }
            ProviderRoute::OpenAi => {
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Connect directly to OpenAI's Responses API. Paste an API key (saved privately with 0600 permissions outside the workspace) or select an existing key file.",
                        )
                        .size(12.5_f32)
                        .color(p.muted),
                    )
                    .wrap(),
                );
                ui.add_space(6.0_f32);
                let key_lbl = ui.label(
                    design::semibold("OpenAI API key", theme::BUTTON_TEXT).color(p.text),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.platform_key_input)
                        .font(egui::FontId::proportional(theme::BODY_TEXT))
                        .password(true)
                        .hint_text("sk-… (or leave blank to use the key file below)")
                        .desired_width(f32::INFINITY),
                )
                .labelled_by(key_lbl.id);
                ui.add_space(6.0_f32);
                path_field(
                    ui,
                    ctx,
                    &mut self.platform_key,
                    PathFieldSpec {
                        label: "Private key file (optional / saved destination)",
                        hint: "~/.local/state/ai-personas/keys/openai.key",
                        button_label: "Choose key file…",
                        folder: false,
                        target: PathFieldTarget::PlatformKey,
                    },
                    &mut self.file_picker,
                );
                ui.add_space(8.0_f32);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                    ui.label(RichText::new("Quick model:").size(11.5_f32).color(p.muted));
                    for preset in ["gpt-5.4", "gpt-5-mini", "o3"] {
                        ui.selectable_value(&mut self.model, preset.into(), preset)
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                    }
                });
                ui.add_space(5.0_f32);
                model_and_effort_fields(
                    ui,
                    &mut self.model,
                    &mut self.effort,
                    ModelEffortSpec {
                        model_label: "Model",
                        model_hint: "e.g. gpt-5.4",
                        effort_hint: "low, medium, high, xhigh",
                        quick_levels: &["low", "medium", "high", "xhigh"],
                        split_width: 340.0_f32,
                        model_ratio: 0.50_f32,
                    },
                );
            }
            ProviderRoute::Anthropic => {
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Connect directly to Anthropic's Messages API. Paste an API key (saved privately with 0600 permissions outside the workspace) or select an existing key file.",
                        )
                        .size(12.5_f32)
                        .color(p.muted),
                    )
                    .wrap(),
                );
                ui.add_space(6.0_f32);
                let key_lbl = ui.label(
                    design::semibold("Anthropic API key", theme::BUTTON_TEXT).color(p.text),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.anthropic_key_input)
                        .font(egui::FontId::proportional(theme::BODY_TEXT))
                        .password(true)
                        .hint_text("sk-ant-… (or leave blank to use the key file below)")
                        .desired_width(f32::INFINITY),
                )
                .labelled_by(key_lbl.id);
                ui.add_space(6.0_f32);
                path_field(
                    ui,
                    ctx,
                    &mut self.anthropic_key_file,
                    PathFieldSpec {
                        label: "Private key file (optional / saved destination)",
                        hint: "~/.local/state/ai-personas/keys/anthropic.key",
                        button_label: "Choose key file…",
                        folder: false,
                        target: PathFieldTarget::AnthropicKeyFile,
                    },
                    &mut self.file_picker,
                );
                ui.add_space(8.0_f32);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                    ui.label(RichText::new("Quick model:").size(11.5_f32).color(p.muted));
                    for preset in [
                        "claude-sonnet-4-5",
                        "claude-opus-4-6",
                        "claude-sonnet-4-6",
                        "claude-haiku-4-5",
                    ] {
                        if ui
                            .selectable_value(&mut self.model, preset.into(), preset)
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .changed()
                            && self.effort.trim().is_empty()
                        {
                            self.effort = "default".into();
                        }
                    }
                });
                ui.add_space(5.0_f32);
                model_and_effort_fields(
                    ui,
                    &mut self.model,
                    &mut self.effort,
                    ModelEffortSpec {
                        model_label: "Anthropic model",
                        model_hint: "e.g. claude-sonnet-4-5",
                        effort_hint: "default, low, medium, high",
                        quick_levels: &["default", "low", "medium", "high"],
                        split_width: 400.0_f32,
                        model_ratio: 0.56_f32,
                    },
                );
            }
            ProviderRoute::Gemini => {
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Connect directly to Google's Gemini API (AI Studio). Paste an API key (saved privately with 0600 permissions outside the workspace) or select an existing key file.",
                        )
                        .size(12.5_f32)
                        .color(p.muted),
                    )
                    .wrap(),
                );
                ui.add_space(6.0_f32);
                let key_lbl = ui.label(
                    design::semibold("Gemini API key", theme::BUTTON_TEXT).color(p.text),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.gemini_key_input)
                        .font(egui::FontId::proportional(theme::BODY_TEXT))
                        .password(true)
                        .hint_text("AIza… (or leave blank to use the key file below)")
                        .desired_width(f32::INFINITY),
                )
                .labelled_by(key_lbl.id);
                ui.add_space(6.0_f32);
                path_field(
                    ui,
                    ctx,
                    &mut self.gemini_key_file,
                    PathFieldSpec {
                        label: "Private key file (optional / saved destination)",
                        hint: "~/.local/state/ai-personas/keys/gemini.key",
                        button_label: "Choose key file…",
                        folder: false,
                        target: PathFieldTarget::GeminiKeyFile,
                    },
                    &mut self.file_picker,
                );
                ui.add_space(8.0_f32);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                    ui.label(RichText::new("Quick model:").size(11.5_f32).color(p.muted));
                    for preset in [
                        "gemini-2.5-flash",
                        "gemini-2.5-pro",
                        "gemini-2.5-flash-lite",
                        "gemini-2.0-flash",
                    ] {
                        if ui
                            .selectable_value(&mut self.model, preset.into(), preset)
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .changed()
                            && self.effort.trim().is_empty()
                        {
                            self.effort = "default".into();
                        }
                    }
                });
                ui.add_space(5.0_f32);
                model_and_effort_fields(
                    ui,
                    &mut self.model,
                    &mut self.effort,
                    ModelEffortSpec {
                        model_label: "Gemini model",
                        model_hint: "e.g. gemini-2.5-flash",
                        effort_hint: "default, low, medium, high",
                        quick_levels: &["default", "low", "medium", "high"],
                        split_width: 400.0_f32,
                        model_ratio: 0.56_f32,
                    },
                );
            }
            ProviderRoute::Remote => {
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Connect to any OpenAI-compatible remote API or self-hosted server (DeepSeek, Groq, Together, vLLM, SSH tunnel). HTTPS is required for remote hosts; API key is optional.",
                        )
                        .size(12.5_f32)
                        .color(p.muted),
                    )
                    .wrap(),
                );
                ui.add_space(6.0_f32);
                field_with_hint(
                    ui,
                    "Endpoint Base URL",
                    &mut self.remote_endpoint,
                    "https://api.deepseek.com/v1  or  http://127.0.0.1:8000/v1",
                );
                ui.add_space(4.0_f32);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                    ui.label(RichText::new("Presets:").size(11.5_f32).color(p.muted));
                    for (name, url, default_model) in [
                        ("DeepSeek", "https://api.deepseek.com/v1", "deepseek-chat"),
                        (
                            "Groq",
                            "https://api.groq.com/openai/v1",
                            "llama-3.3-70b-versatile",
                        ),
                        ("Together", "https://api.together.xyz/v1", ""),
                        ("SSH / Loopback", "http://127.0.0.1:8000/v1", ""),
                    ] {
                        let active = self.remote_endpoint.trim().trim_end_matches('/') == url;
                        if ui
                            .selectable_label(active, name)
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(url)
                            .clicked()
                        {
                            self.remote_endpoint = url.to_owned();
                            if self.model.trim().is_empty() && !default_model.is_empty() {
                                self.model = default_model.to_owned();
                            }
                            if self.effort.trim().is_empty() {
                                self.effort = "default".into();
                            }
                        }
                    }
                });
                if !self.remote_endpoint.trim().is_empty() {
                    if let Err(err) =
                        ai_personas::provider::capability_probe::normalize_remote_endpoint_base(
                            self.remote_endpoint.trim(),
                        )
                    {
                        ui.add_space(3.0_f32);
                        ui.label(
                            RichText::new(err)
                                .size(11.5_f32)
                                .color(p.ink(theme::CORAL)),
                        );
                    }
                }
                ui.add_space(6.0_f32);
                let key_lbl = ui.label(
                    design::semibold(
                        "API key (optional — leave blank for keyless / SSH tunnels)",
                        theme::BUTTON_TEXT,
                    )
                    .color(p.text),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.remote_key_input)
                        .font(egui::FontId::proportional(theme::BODY_TEXT))
                        .password(true)
                        .hint_text("Optional bearer token (saved privately with 0600)")
                        .desired_width(f32::INFINITY),
                )
                .labelled_by(key_lbl.id);
                ui.add_space(6.0_f32);
                path_field(
                    ui,
                    ctx,
                    &mut self.remote_key_file,
                    PathFieldSpec {
                        label: "Private key file (optional)",
                        hint: "Leave blank for keyless endpoint",
                        button_label: "Choose key file…",
                        folder: false,
                        target: PathFieldTarget::RemoteKeyFile,
                    },
                    &mut self.file_picker,
                );
                ui.add_space(8.0_f32);
                model_and_effort_fields(
                    ui,
                    &mut self.model,
                    &mut self.effort,
                    ModelEffortSpec {
                        model_label: "Model ID",
                        model_hint: "e.g. deepseek-chat, llama-3.3-70b-versatile, Qwen/Qwen3-32B",
                        effort_hint: "default, low, medium, high",
                        quick_levels: &["default", "low", "medium", "high"],
                        split_width: 400.0_f32,
                        model_ratio: 0.56_f32,
                    },
                );
            }
            ProviderRoute::Acp => {
                let agents = self
                    .acp_brain_agents
                    .get_or_insert_with(
                        ai_personas::provider::acp::list_installed_acp_brain_agents,
                    )
                    .clone();
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Run persona character forming and active turns directly over an installed stdio ACP CLI harness (opencode, antigravity, gemini_cli, claude, codex) in strict toolless JSON mode — no separate API key required.",
                        )
                        .size(12.5_f32)
                        .color(p.muted),
                    )
                    .wrap(),
                );
                ui.add_space(6.0_f32);
                ui.horizontal(|ui| {
                    ui.label(design::semibold("ACP Harness", theme::BUTTON_TEXT).color(p.text));
                    design::action_at_right(ui, |ui| {
                        if theme::ghost_btn(ui, "Rescan")
                            .on_hover_text("Re-scan PATH for installed stdio ACP CLI agents")
                            .clicked()
                        {
                            self.acp_brain_agents = Some(
                                ai_personas::provider::acp::list_installed_acp_brain_agents(),
                            );
                        }
                    });
                });
                ui.add_space(4.0_f32);
                if agents.is_empty() {
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "No installed stdio ACP CLI harness found in PATH (supported: opencode, antigravity, gemini_cli, claude-agent-acp, codex-acp).",
                            )
                            .size(12.0_f32)
                            .color(p.ink(theme::CORAL)),
                        )
                        .wrap(),
                    );
                } else {
                    let auto_target = agents
                        .first()
                        .map(|a| a.display_name.as_str())
                        .unwrap_or("first installed");
                    let is_auto = self.acp_agent.trim().is_empty()
                        || self.acp_agent.trim().eq_ignore_ascii_case("auto");
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 4.0_f32);
                        if ui
                            .selectable_label(is_auto, format!("Auto ({auto_target})"))
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(format!(
                                "Automatically selects the highest-priority installed StdioAcp harness ({auto_target}) with multi-harness fallback."
                            ))
                            .clicked()
                        {
                            self.acp_agent = "auto".into();
                        }
                        for agent in &agents {
                            let active = !is_auto
                                && self.acp_agent.trim().eq_ignore_ascii_case(&agent.id);
                            let tip = match agent.resolved_path.as_ref() {
                                Some(path) => format!(
                                    "{} ({}) · {}",
                                    agent.display_name,
                                    agent.id,
                                    path.display()
                                ),
                                None => format!("{} ({})", agent.display_name, agent.id),
                            };
                            if ui
                                .selectable_label(
                                    active,
                                    format!("{} ({})", agent.display_name, agent.id),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(tip)
                                .clicked()
                            {
                                self.acp_agent = agent.id.clone();
                            }
                        }
                    });
                }
                ui.add_space(6.0_f32);
                field_with_hint(
                    ui,
                    "Model override (optional)",
                    &mut self.acp_model,
                    "auto (use harness default model)",
                );
            }
            ProviderRoute::Config => {
                path_field(
                    ui,
                    ctx,
                    &mut self.provider_file,
                    PathFieldSpec {
                        label: "Provider configuration file",
                        hint: "Path to provider configuration file",
                        button_label: "Choose file…",
                        folder: false,
                        target: PathFieldTarget::ProviderFile,
                    },
                    &mut self.file_picker,
                );
                ui.add_space(2.0_f32);
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Uses that file's model, reasoning and credential references from this process's environment.",
                        )
                        .size(12.5_f32)
                        .color(p.muted),
                    )
                    .wrap(),
                );
            }
            ProviderRoute::Codex => {
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Use your Codex account connection. Persona reasoning calls the provider directly.",
                        )
                        .size(13.0_f32)
                        .color(p.muted),
                    )
                    .wrap(),
                );
                ui.add_space(6.0_f32);
                ui.horizontal_wrapped(|ui| {
                    if ui.button("Check account").clicked() {
                        self.account_action(ctx, None);
                    }
                    if ui.button("Sign in").clicked() {
                        self.account_action(ctx, Some(false));
                    }
                    if ui.button("Device sign-in").clicked() {
                        self.account_action(ctx, Some(true));
                    }
                    if ui.button("Load models").clicked() {
                        self.load_models(ctx, false);
                    }
                });
                if !self.account.is_null() {
                    ui.add_space(8.0_f32);
                    let connected = self.account["connected"] == true;
                    let tint = if connected {
                        theme::GREEN
                    } else {
                        theme::ACCENT
                    };
                    let card_fill = p
                        .panel
                        .lerp_to_gamma(tint, if dark { 0.10_f32 } else { 0.09_f32 });
                    let tint_ink = p.ink_on(tint, card_fill);
                    egui::Frame::new()
                        .fill(card_fill)
                        .stroke(egui::Stroke::new(
                            1.0_f32,
                            if dark {
                                tint.gamma_multiply(0.42_f32)
                            } else {
                                tint_ink.gamma_multiply(0.28_f32)
                            },
                        ))
                        .corner_radius(7)
                        .inner_margin(egui::Margin::symmetric(12, 9))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            if connected {
                                ui.horizontal_wrapped(|ui| {
                                    let (dot, _) = ui.allocate_exact_size(
                                        egui::Vec2::splat(8.0_f32),
                                        egui::Sense::hover(),
                                    );
                                    ui.painter().circle_filled(dot.center(), 4.0_f32, tint_ink);
                                    ui.label(
                                        design::semibold(
                                            format!(
                                                "Connected: {}",
                                                self.account["email"]
                                                    .as_str()
                                                    .unwrap_or("Codex account")
                                            ),
                                            13.0_f32,
                                        )
                                        .color(p.text),
                                    );
                                    if let Some(plan) = self.account["plan"]
                                        .as_str()
                                        .filter(|s| !s.trim().is_empty())
                                    {
                                        theme::badge(ui, plan, theme::GREEN);
                                    }
                                });
                            } else {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(
                                            "Sign in with a ChatGPT account to use this connection.",
                                        )
                                        .size(13.0_f32)
                                        .color(tint_ink),
                                    )
                                    .wrap(),
                                );
                            }
                        });
                }
                ui.add_space(8.0_f32);
                if let Some(models) = self.models["models"].as_array().filter(|m| !m.is_empty()) {
                    let trimmed_model = self.model.trim();
                    let selected_display: String = if trimmed_model.is_empty() {
                        "Choose a model".to_owned()
                    } else {
                        models
                            .iter()
                            .find(|m| m["slug"].as_str() == Some(trimmed_model))
                            .and_then(|m| m["display_name"].as_str())
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or(trimmed_model)
                            .to_owned()
                    };
                    let selected_efforts: Vec<String> = models
                        .iter()
                        .find(|m| m["slug"].as_str() == Some(trimmed_model))
                        .and_then(|m| m["efforts"].as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|e| e["label"].as_str().or_else(|| e.as_str()))
                                .filter(|s| !s.trim().is_empty())
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    let effort_choices: Vec<String> = if selected_efforts.is_empty() {
                        ["low", "medium", "high", "xhigh"]
                            .into_iter()
                            .map(str::to_owned)
                            .collect()
                    } else {
                        selected_efforts
                    };
                    let trimmed_effort = self.effort.trim();
                    let effort_selected: String = if trimmed_effort.is_empty() {
                        "Choose effort".to_owned()
                    } else {
                        trimmed_effort.to_owned()
                    };
                    let model_missing = trimmed_model.is_empty();
                    let gap = 10.0_f32;
                    let total_w = ui.available_width().max(220.0_f32);
                    let wide_row = total_w >= 340.0_f32;
                    let model_w = if wide_row {
                        ((total_w - gap) * 0.62_f32).floor().max(150.0_f32)
                    } else {
                        total_w
                    };
                    let effort_w = if wide_row {
                        (total_w - gap - model_w).max(110.0_f32)
                    } else {
                        total_w
                    };
                    let paint_model_picker = |ui: &mut egui::Ui,
                                              model: &mut String,
                                              effort: &mut String| {
                        ui.allocate_ui_with_layout(
                            egui::vec2(model_w, 20.0_f32),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.set_min_height(20.0_f32);
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                ui.label(design::semibold("Model", 12.5_f32).color(p.text));
                                if model_missing {
                                    design::pill_tag(ui, "Required", theme::ACCENT, true, false);
                                }
                            },
                        );
                        ui.add_space(3.0_f32);
                        ui.scope(|ui| {
                            if model_missing {
                                let accent_stroke =
                                    egui::Stroke::new(1.25_f32, p.border_for(theme::ACCENT));
                                ui.visuals_mut().widgets.inactive.bg_stroke = accent_stroke;
                                ui.visuals_mut().widgets.hovered.bg_stroke =
                                    egui::Stroke::new(1.35_f32, p.ink(theme::ACCENT));
                            }
                            egui::ComboBox::from_id_salt("new-model")
                                .width(model_w)
                                .truncate()
                                .selected_text(selected_display.as_str())
                                .show_ui(ui, |ui| {
                                    for choice in models {
                                        if let Some(slug) = choice["slug"].as_str() {
                                            if ui
                                                .selectable_value(
                                                    model,
                                                    slug.into(),
                                                    choice["display_name"].as_str().unwrap_or(slug),
                                                )
                                                .changed()
                                            {
                                                let choice_efforts: Vec<&str> = choice["efforts"]
                                                    .as_array()
                                                    .map(|arr| {
                                                        arr.iter()
                                                            .filter_map(|e| {
                                                                e["label"]
                                                                    .as_str()
                                                                    .or_else(|| e.as_str())
                                                            })
                                                            .map(str::trim)
                                                            .filter(|s| !s.is_empty())
                                                            .collect()
                                                    })
                                                    .unwrap_or_default();
                                                let current_effort = effort.trim();
                                                let unsupported = !choice_efforts.is_empty()
                                                    && !choice_efforts.contains(&current_effort);
                                                if current_effort.is_empty() || unsupported {
                                                    let def = choice["default_effort"]
                                                        .as_str()
                                                        .unwrap_or("")
                                                        .trim();
                                                    if !def.is_empty() {
                                                        *effort = def.into();
                                                    }
                                                }
                                            }
                                        }
                                    }
                                });
                        });
                    };
                    let paint_effort_picker = |ui: &mut egui::Ui, effort: &mut String| {
                        ui.allocate_ui_with_layout(
                            egui::vec2(effort_w, 20.0_f32),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.set_min_height(20.0_f32);
                                ui.label(
                                    design::semibold("Reasoning effort", 12.5_f32).color(p.text),
                                );
                            },
                        );
                        ui.add_space(3.0_f32);
                        egui::ComboBox::from_id_salt("new-effort")
                            .width(effort_w)
                            .truncate()
                            .selected_text(effort_selected.as_str())
                            .show_ui(ui, |ui| {
                                for label in &effort_choices {
                                    ui.selectable_value(effort, label.clone(), label.as_str());
                                }
                            });
                    };
                    if wide_row {
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            ui.vertical(|ui| {
                                ui.set_width(model_w);
                                paint_model_picker(ui, &mut self.model, &mut self.effort);
                            });
                            ui.vertical(|ui| {
                                ui.set_width(effort_w);
                                paint_effort_picker(ui, &mut self.effort);
                            });
                        });
                    } else {
                        paint_model_picker(ui, &mut self.model, &mut self.effort);
                        ui.add_space(6.0_f32);
                        paint_effort_picker(ui, &mut self.effort);
                    }
                } else {
                    model_and_effort_fields(
                        ui,
                        &mut self.model,
                        &mut self.effort,
                        ModelEffortSpec {
                            model_label: "Model",
                            model_hint: "e.g. gpt-6.2-astra",
                            effort_hint: "low, medium, high, xhigh",
                            quick_levels: &["low", "medium", "high", "xhigh"],
                            split_width: 340.0_f32,
                            model_ratio: 0.50_f32,
                        },
                    );
                    ui.add_space(3.0_f32);
                    let hint_text = self.codex_models_hint.as_deref().unwrap_or(
                        "Enter a model slug directly or click Load models above to pick from your Codex catalogue.",
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(hint_text)
                                .size(12.0_f32)
                                .color(p.muted),
                        )
                        .wrap(),
                    );
                }
                if !self.model.trim().is_empty() {
                    ui.add_space(8.0_f32);
                    let model = self.model.trim();
                    let effort = self.effort.trim();
                    let summary = if effort.is_empty() {
                        format!("{model}  ·  effort unset")
                    } else {
                        format!("{model}  ·  {effort} reasoning")
                    };
                    egui::Frame::new()
                        .fill(p.field)
                        .stroke(egui::Stroke::new(1.0_f32, p.hairline))
                        .corner_radius(6)
                        .inner_margin(egui::Margin::symmetric(10, 6))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new("ACTIVE MODEL")
                                        .monospace()
                                        .size(11.0_f32)
                                        .color(p.ink(p.accent)),
                                );
                                ui.label(design::semibold(summary, 13.0_f32).color(p.text));
                            });
                        });
                }
                ui.add_space(6.0_f32);
                egui::CollapsingHeader::new(
                    RichText::new("Advanced Codex paths & manual model override")
                        .size(12.0_f32)
                        .color(p.muted),
                )
                .id_salt("wizard-codex-advanced")
                .show(ui, |ui| {
                    ui.add_space(4.0_f32);
                    field(ui, "Codex executable", &mut self.codex.executable);
                    ui.add_space(4.0_f32);
                    field(ui, "Account home", &mut self.codex.host_home);
                    ui.add_space(4.0_f32);
                    field(ui, "Codex home", &mut self.codex.codex_home);
                    ui.add_space(4.0_f32);
                    field_with_hint(ui, "Model override", &mut self.model, "e.g. gpt-6.2-astra");
                    ui.add_space(4.0_f32);
                    field_with_hint(
                        ui,
                        "Reasoning effort override",
                        &mut self.effort,
                        "low, medium, high, xhigh",
                    );
                });
            }
        }
    }

    fn any_acp_workcell_enabled(&self) -> bool {
        if self.fabric.pools.is_empty() && self.fabric.entitlements.is_none() {
            return true;
        }
        self.fabric.google_lanes.antigravity_acp
            || self.fabric.pools.iter().any(|pool| {
                pool.enabled
                    && matches!(
                        pool.surface.as_str(),
                        "antigravity"
                            | "gemini_cli"
                            | "codex_acp"
                            | "claude"
                            | "claude_subscription"
                            | "opencode"
                    )
            })
    }

    fn sync_gemini_workcell_to_fabric(&mut self) {
        let gemini = self.enable_gemini_workcell;
        self.fabric.google_lanes.gemini_tasks_connected_app = gemini;
        for pool in &mut self.fabric.pools {
            if matches!(
                pool.surface.as_str(),
                "gemini_web_tasks" | "gemini_web_chat" | "gemini_web_notebook" | "gemini_web_agent"
            ) {
                pool.enabled = gemini;
            }
        }
        std::thread::spawn(move || {
            if let Ok(registry) = ai_personas::fabric::FabricRegistry::open_default() {
                let _ = ai_personas::fabric::discover_and_enroll_logged_in_subscriptions(&registry);
                for slug in [
                    "gemini_web_tasks",
                    "gemini_web_chat",
                    "gemini_web_notebook",
                    "gemini_web_agent",
                ] {
                    let _ = registry.set_surface_enabled(slug, gemini);
                }
            }
        });
    }

    fn setup_workcell_delegation_card(&mut self, ui: &mut egui::Ui) {
        let p = theme::palette(ui);
        if self.fabric.entitlements.is_none()
            && !self.fabric.probing
            && self.fabric.last_error.is_none()
        {
            self.fabric.refresh_async();
        }
        let acp_on = self.any_acp_workcell_enabled();
        let both_on = self.enable_gemini_workcell && acp_on;
        let any_on = self.enable_gemini_workcell || acp_on;
        let badge_text = if both_on {
            "Default active"
        } else if any_on {
            "Partial"
        } else {
            "Off"
        };
        let badge_color = if any_on { theme::GREEN } else { p.muted };
        let google_hint = self
            .fabric
            .entitlements
            .as_ref()
            .and_then(|e| e.google_oauth_email.as_deref())
            .map(str::to_owned);

        egui::Frame::new()
            .fill(p.field)
            .stroke(egui::Stroke::new(
                1.0_f32,
                if any_on {
                    p.border_for(theme::GREEN)
                } else {
                    p.hairline
                },
            ))
            .corner_radius(8)
            .inner_margin(egui::Margin::symmetric(12, 9))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0_f32;
                    ui.label(
                        RichText::new("DELEGATED WORKCELLS")
                            .monospace()
                            .size(theme::CAPTION_TEXT)
                            .color(p.ink(theme::GREEN)),
                    );
                    design::pill_tag(ui, badge_text, badge_color, true, false);
                    design::pill_tag(
                        ui,
                        &format!("MCP :{} live stream", self.fabric.mcp_gateway_port),
                        p.accent,
                        false,
                        false,
                    );
                });
                ui.add_space(4.0_f32);
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Personas dispatch multi-step research & specialist work to Gemini Browser Tasks and local ACP harnesses by default, streaming live progress onto the Stage.",
                        )
                        .size(theme::SMALL_TEXT)
                        .color(p.muted),
                    )
                    .wrap(),
                );
                ui.add_space(6.0_f32);
                let mut gemini_changed = false;
                ui.horizontal_wrapped(|ui| {
                    let gemini_label = match &google_hint {
                        Some(email) => format!("Gemini Browser Tasks & Chat ({email})"),
                        None => "Gemini Browser Tasks & Chat (warm browser + MCP)".to_owned(),
                    };
                    if ui
                        .checkbox(&mut self.enable_gemini_workcell, gemini_label)
                        .changed()
                    {
                        gemini_changed = true;
                    }
                    ui.checkbox(
                        &mut self.elastic_pools,
                        RichText::new("Elastic multi-pool routing (opt-in)")
                            .size(theme::SMALL_TEXT)
                            .color(p.text),
                    )
                    .on_hover_text(
                        "When enabled, personas may route across multiple healthy enrolled provider pools in fabric.sqlite instead of staying pinned to one primary connection.",
                    );
                });
                if gemini_changed {
                    self.gemini_workcell_user_touched = true;
                    self.sync_gemini_workcell_to_fabric();
                }
                ui.add_space(5.0_f32);
                crate::desktop::fabric::render_chrome_acp_bridge_strip(
                    ui,
                    &p,
                    &mut self.fabric,
                );
                ui.add_space(6.0_f32);
                crate::desktop::fabric::render_acp_agents_section(
                    ui,
                    &p,
                    &mut self.fabric,
                    true,
                );
            });
    }

    fn setup_brief_and_workspace(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        progress: &SetupProgress,
    ) {
        self.sync_initial_invitees();
        let p = theme::palette(ui);
        let is_social = self.opening_kind == OpeningKind::Social;
        let has_brief = !self.initial_brief.trim().is_empty();
        let has_opening = is_social || has_brief;
        let badge = if has_opening && self.auto_run_brief && !self.initial_invitees.is_empty() {
            Some(("Auto-start", theme::GREEN))
        } else if is_social {
            Some(("Evening Tea", p.purple))
        } else if has_brief {
            Some(("Brief queued", p.accent))
        } else if !progress.workspace_ready {
            Some(("Needs paths", theme::ACCENT))
        } else {
            Some(("Optional", p.muted))
        };
        let (card_eyebrow, card_title, card_subtitle) = if is_social {
            (
                "03 · Opening",
                "Evening Tea",
                "Unhurried fellowship with zero assigned deliverables — opening topic is optional.",
            )
        } else {
            (
                "03 · Opening",
                "Opening door",
                "Commission a first task, open an Evening Tea, or leave blank to enter a quiet studio.",
            )
        };
        let resp = onboarding_card(
            ui,
            card_eyebrow,
            card_title,
            card_subtitle,
            badge,
            has_opening && progress.workspace_ready,
            |ui| {
                let prev_kind = self.opening_kind;
                if design::segmented_tabs(
                    ui,
                    "create-opening-kind",
                    &mut self.opening_kind,
                    &[
                        (OpeningKind::Task, "Task commission", None),
                        (OpeningKind::Social, "Evening Tea", None),
                    ],
                    Some(if is_social { p.purple } else { theme::ACCENT }),
                ) {
                    if self.opening_kind != prev_kind {
                        if self.opening_kind == OpeningKind::Social
                            && !self.invitees_unassigned
                            && self.initial_invitees.len() <= 1
                        {
                            let ids = persona_slug_ids(&self.personas);
                            let target = ids.len().min(3);
                            for id in ids {
                                if self.initial_invitees.len() >= target {
                                    break;
                                }
                                self.initial_invitees.insert(id);
                            }
                            self.invitees_customized = false;
                        } else if !self.invitees_customized && !self.invitees_unassigned {
                            self.initial_invitees =
                                default_invitees_for_mode(&self.personas, self.opening_kind);
                        }
                    }
                    ctx.request_repaint();
                }
                let is_social = self.opening_kind == OpeningKind::Social;
                let has_opening = is_social || !self.initial_brief.trim().is_empty();
                ui.add_space(2.0_f32);
                let hint_text = if is_social {
                    "Optional topic or prompt for Evening Tea (leave blank for an open room)…"
                } else {
                    "Describe the first task or open question…"
                };
                let brief_resp = ui.add(
                    egui::TextEdit::multiline(&mut self.initial_brief)
                        .font(egui::FontId::proportional(theme::BODY_TEXT))
                        .desired_rows(2)
                        .desired_width(f32::INFINITY)
                        .hint_text(hint_text),
                );
                if brief_resp.changed() {
                    self.sync_auto_workspace_paths();
                }

                let persona_ids = persona_slug_ids(&self.personas);
                if has_opening {
                    let (invited_names, _) = self.invited_and_hallway_names(&persona_ids);
                    let has_invitees = !invited_names.is_empty();
                    ui.add_space(2.0_f32);
                    ui.horizontal_wrapped(|ui| {
                        let auto_label = match invited_names.as_slice() {
                            [single] => {
                                if is_social {
                                    format!("Start conversation with {single} immediately")
                                } else {
                                    format!("Start {single} immediately")
                                }
                            }
                            other if !other.is_empty() => {
                                format!("Start {} invited colleagues immediately", other.len())
                            }
                            _ => "Start invited colleagues immediately".to_owned(),
                        };
                        ui.add_enabled(
                            has_invitees,
                            egui::Checkbox::new(&mut self.auto_run_brief, auto_label),
                        )
                        .on_disabled_hover_text(
                            "Invite at least one colleague to auto-start on open; unassigned rooms wait in the studio.",
                        );
                        design::action_at_right(ui, |ui| {
                            let len = self.initial_brief.trim().chars().count();
                            let noun = if len == 1 { "char" } else { "chars" };
                            ui.label(
                                RichText::new(format!("{len} {noun}"))
                                    .size(11.5_f32)
                                    .color(p.muted),
                            );
                        });
                    });
                }

                if !persona_ids.is_empty() {
                    let dark = ui.visuals().dark_mode;
                    let show_picker = has_opening || self.show_opening_invitees;
                    if !show_picker {
                        let (invited_names, hallway_names) =
                            self.invited_and_hallway_names(&persona_ids);
                        ui.add_space(2.0_f32);
                        ui.horizontal(|ui| {
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if theme::ghost_btn(ui, "Change ▾")
                                    .on_hover_text("Customize which colleagues receive the first invitation")
                                    .clicked()
                                {
                                    self.show_opening_invitees = true;
                                }
                                ui.with_layout(
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        let summary = if invited_names.is_empty() {
                                            format!(
                                                "First invitation: Open studio · {} quiet neighbors",
                                                hallway_names.len()
                                            )
                                        } else if hallway_names.is_empty() {
                                            format!(
                                                "First invitation (when brief added): {}",
                                                invited_names.join(", ")
                                            )
                                        } else {
                                            format!(
                                                "First invitation (when brief added): {} · {} quiet {}",
                                                invited_names.join(", "),
                                                hallway_names.len(),
                                                if hallway_names.len() == 1 {
                                                    "neighbor"
                                                } else {
                                                    "neighbors"
                                                }
                                            )
                                        };
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(summary)
                                                    .size(11.5_f32)
                                                    .color(p.muted),
                                            )
                                            .truncate(),
                                        );
                                    },
                                );
                            });
                        });
                    } else {
                        let scope_hue = if is_social { p.purple } else { p.accent };
                        let total = persona_ids.len();
                        let mut scope_pills: Vec<(usize, String, String)> = Vec::new();
                        scope_pills.push((
                            1,
                            "Solo (1)".to_owned(),
                            "Invite 1 colleague to start (others stay in the quiet hallway)".to_owned(),
                        ));
                        if total >= 2 {
                            scope_pills.push((
                                2,
                                "Pair (2)".to_owned(),
                                "Invite 2 colleagues to start together".to_owned(),
                            ));
                        }
                        if total >= 3 {
                            scope_pills.push((
                                3,
                                "Trio (3)".to_owned(),
                                "Invite 3 colleagues to start together".to_owned(),
                            ));
                        }
                        if total > 3 {
                            scope_pills.push((
                                total,
                                format!("All ({total})"),
                                format!("Invite all {total} colleagues in this studio"),
                            ));
                        }
                        scope_pills.push((
                            0,
                            "Open studio (0)".to_owned(),
                            "Open the studio with zero initial invitees so colleagues can be invited voluntarily later".to_owned(),
                        ));

                        let mut clicked_scope: Option<usize> = None;
                        let mut toggle_invitee: Option<(String, bool)> = None;

                        ui.add_space(2.0_f32);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 4.0_f32);
                            ui.label(
                                design::semibold("First invitation", 12.0_f32).color(p.text),
                            );
                            for (target_count, label, tip) in &scope_pills {
                                let active = self.initial_invitees.len() == *target_count;
                                let fill = if active {
                                    p.panel.lerp_to_gamma(
                                        scope_hue,
                                        if dark { 0.20_f32 } else { 0.12_f32 },
                                    )
                                } else {
                                    p.field
                                };
                                let text_ink = if active {
                                    p.ink_on(scope_hue, fill)
                                } else {
                                    p.muted
                                };
                                let stroke_color = if active {
                                    p.border.lerp_to_gamma(scope_hue, 0.60_f32)
                                } else {
                                    p.border
                                };
                                let text = if active {
                                    design::semibold(label.as_str(), 11.0_f32).color(text_ink)
                                } else {
                                    design::medium(label.as_str(), 11.0_f32).color(text_ink)
                                };
                                let btn = egui::Button::new(text)
                                    .fill(fill)
                                    .stroke(egui::Stroke::new(1.0_f32, stroke_color))
                                    .corner_radius(10)
                                    .min_size(egui::vec2(0.0_f32, 21.0_f32));
                                if ui
                                    .add(btn)
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(tip.as_str())
                                    .clicked()
                                {
                                    clicked_scope = Some(*target_count);
                                }
                            }
                            if !has_opening && theme::ghost_btn(ui, "Hide ▴").clicked() {
                                self.show_opening_invitees = false;
                            }
                        });

                        ui.add_space(4.0_f32);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 4.0_f32);
                            for (idx, (persona, slug_id)) in
                                self.personas.iter().zip(persona_ids.iter()).enumerate()
                            {
                                let selected = self.initial_invitees.contains(slug_id.as_str());
                                let hue = neural::persona_color(slug_id);
                                let fill = if selected {
                                    p.panel
                                        .lerp_to_gamma(hue, if dark { 0.22_f32 } else { 0.14_f32 })
                                } else {
                                    p.field
                                };
                                let text_ink = if selected {
                                    p.ink_on(hue, fill)
                                } else {
                                    p.muted
                                };
                                let stroke_color = if selected {
                                    p.border.lerp_to_gamma(hue, 0.65_f32)
                                } else {
                                    p.border
                                };
                                let display_name = persona_display_name(persona, idx);
                                let chip_label = if selected {
                                    format!("✓ {display_name}")
                                } else {
                                    display_name.clone()
                                };
                                let btn = egui::Button::new(
                                    design::semibold(&chip_label, 11.5_f32).color(text_ink),
                                )
                                .fill(fill)
                                .stroke(egui::Stroke::new(1.0_f32, stroke_color))
                                .corner_radius(11)
                                .min_size(egui::vec2(0.0_f32, 22.0_f32));
                                let activity_noun = if is_social {
                                    "Evening Tea conversation"
                                } else {
                                    "opening commission"
                                };
                                let tip = if selected {
                                    format!("Remove {display_name} from the {activity_noun}")
                                } else {
                                    format!("Invite {display_name} to the {activity_noun}")
                                };
                                if ui
                                    .add(btn)
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(tip)
                                    .clicked()
                                {
                                    toggle_invitee = Some((slug_id.clone(), selected));
                                }
                            }
                        });

                        if let Some(target_count) = clicked_scope {
                            if target_count == 0 {
                                self.initial_invitees.clear();
                                self.invitees_unassigned = true;
                            } else {
                                self.initial_invitees =
                                    persona_ids.iter().take(target_count).cloned().collect();
                                self.invitees_unassigned = false;
                            }
                            self.invitees_customized = true;
                        } else if let Some((slug_id, was_selected)) = toggle_invitee {
                            if was_selected {
                                self.initial_invitees.remove(&slug_id);
                                self.invitees_unassigned = self.initial_invitees.is_empty();
                            } else {
                                self.initial_invitees.insert(slug_id);
                                self.invitees_unassigned = false;
                            }
                            self.invitees_customized = true;
                        }

                        let (invited_names, hallway_names) =
                            self.invited_and_hallway_names(&persona_ids);
                        ui.add_space(4.0_f32);
                        let mut room_job = egui::text::LayoutJob::default();
                        let room_fmt = egui::TextFormat {
                            font_id: egui::FontId::new(12.0_f32, theme::font_semibold()),
                            color: if invited_names.is_empty() {
                                p.muted
                            } else {
                                p.text
                            },
                            ..Default::default()
                        };
                        let hallway_fmt = egui::TextFormat {
                            font_id: egui::FontId::proportional(12.0_f32),
                            color: p.muted,
                            ..Default::default()
                        };
                        if invited_names.is_empty() {
                            room_job.append("Invited (0)", 0.0_f32, room_fmt);
                        } else {
                            room_job.append(
                                &format!(
                                    "Invited ({}): {}",
                                    invited_names.len(),
                                    invited_names.join(", ")
                                ),
                                0.0_f32,
                                room_fmt,
                            );
                        }
                        if hallway_names.is_empty() {
                            room_job.append(" · Quiet hallway (0)", 0.0_f32, hallway_fmt);
                        } else {
                            room_job.append(
                                &format!(
                                    " · Quiet hallway ({}): {}",
                                    hallway_names.len(),
                                    hallway_names.join(", ")
                                ),
                                0.0_f32,
                                hallway_fmt,
                            );
                        }
                        ui.add(egui::Label::new(room_job).wrap());

                        if is_social && invited_names.len() == 1 {
                            ui.add_space(3.0_f32);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(
                                        "1 colleague invited — Evening Tea works best with 2+ colleagues so peers can talk with each other.",
                                    )
                                    .size(11.5_f32)
                                    .color(p.ink(p.amber)),
                                )
                                .wrap(),
                            );
                        }

                        ui.add_space(3.0_f32);
                        let note = if invited_names.is_empty() {
                            "Open studio: no colleagues are invited automatically; everyone stays undisturbed in the quiet hallway until you or a colleague invite them voluntarily."
                        } else if is_social {
                            "Only invited colleagues receive this Evening Tea; quiet neighbors stay undisturbed in the hallway until you or a colleague invite them voluntarily."
                        } else {
                            "Only invited colleagues receive this opening; quiet neighbors stay undisturbed in the hallway until you or a colleague invite them voluntarily."
                        };
                        ui.add(
                            egui::Label::new(RichText::new(note).size(11.5_f32).color(p.muted))
                                .wrap(),
                        );
                    }
                }

                // Quiet 1-line auto-synced workspace path caption (expands only when clicked or missing)
                ui.add_space(2.0_f32);
                design::divider_h(ui);
                ui.add_space(1.0_f32);

                let expanded_folders = self.show_folder_settings || !progress.workspace_ready;
                let slug_preview = std::path::Path::new(self.working_directory.trim())
                    .file_name()
                    .map(|n| {
                        let raw = n.to_string_lossy();
                        if let Some(hex) = raw.strip_prefix("workspace-") {
                            if hex.len() >= 16 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                                return format!("Auto (…/workspace-{}…)", &hex[..6]);
                            }
                        }
                        format!("…/{raw}")
                    })
                    .filter(|s| s.len() > 2)
                    .unwrap_or_else(|| {
                        if self.working_directory.trim().is_empty() {
                            "(folder not set)".to_owned()
                        } else {
                            self.working_directory.trim().to_owned()
                        }
                    });
                let full_tip = format!(
                    "Working folder: {}\nState folder: {}",
                    self.working_directory.trim(),
                    self.state_root.trim()
                );

                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let toggle_label = if expanded_folders {
                            "Hide folders ▴"
                        } else {
                            "Customize folders ▾"
                        };
                        if theme::ghost_btn(ui, toggle_label).clicked() {
                            self.show_folder_settings = !expanded_folders;
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                            ui.label(
                                RichText::new("Workspace folder:")
                                    .size(12.0_f32)
                                    .color(p.muted),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&slug_preview)
                                        .monospace()
                                        .size(11.5_f32)
                                        .color(if progress.workspace_ready {
                                            p.text
                                        } else {
                                            p.ink(theme::ACCENT)
                                        }),
                                )
                                .truncate(),
                            )
                            .on_hover_text(full_tip);
                        });
                    });
                });

                if expanded_folders {
                    ui.add_space(8.0_f32);
                    if path_field(
                        ui,
                        ctx,
                        &mut self.working_directory,
                        PathFieldSpec {
                            label: "Working folder",
                            hint: "Folder containing project files",
                            button_label: "Browse…",
                            folder: true,
                            target: PathFieldTarget::WorkingDirectory,
                        },
                        &mut self.file_picker,
                    ) {
                        self.working_dir_customized = !self.working_directory.trim().is_empty();
                    }
                    ui.add_space(2.0_f32);
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "Folder containing project files this ensemble can import. Deliveries can be exported from the studio.",
                            )
                            .size(11.5_f32)
                            .color(p.muted),
                        )
                        .wrap(),
                    );
                    ui.add_space(7.0_f32);
                    if path_field(
                        ui,
                        ctx,
                        &mut self.state_root,
                        PathFieldSpec {
                            label: "Workspace state folder",
                            hint: "Empty folder for saved workspace state",
                            button_label: "Browse…",
                            folder: true,
                            target: PathFieldTarget::StateRoot,
                        },
                        &mut self.file_picker,
                    ) {
                        self.state_root_customized = !self.state_root.trim().is_empty();
                    }
                }
            },
        );
        if self.scroll_to_step == Some(2) {
            self.scroll_to_step = None;
            resp.scroll_to_me(Some(egui::Align::TOP));
        }
    }
}

fn show_persona_tile_hover(
    resp: egui::Response,
    display_name: &str,
    preset: Option<&'static PersonaPreset>,
    profile: &str,
    color: Color32,
) -> egui::Response {
    if let Some(preset) = preset {
        let name = display_name.to_owned();
        resp.on_hover_ui(move |ui| {
            let tp = theme::palette(ui);
            ui.set_max_width(320.0_f32);
            ui.label(
                design::semibold(format!("{name} · {}", preset.temperament), 12.5_f32)
                    .color(tp.text),
            );
            ui.add(
                egui::Label::new(RichText::new(preset.summary).size(12.0_f32).color(tp.muted))
                    .wrap(),
            );
            let mut job = egui::text::LayoutJob::default();
            job.append(
                "↑ ",
                0.0_f32,
                egui::TextFormat {
                    font_id: egui::FontId::new(11.0_f32, theme::font_semibold()),
                    color: tp.ink(color),
                    ..Default::default()
                },
            );
            job.append(
                preset.drives,
                0.0_f32,
                egui::TextFormat {
                    font_id: egui::FontId::proportional(11.0_f32),
                    color: tp.text.lerp_to_gamma(tp.muted, 0.25_f32),
                    ..Default::default()
                },
            );
            job.append(
                "\n↓ ",
                0.0_f32,
                egui::TextFormat {
                    font_id: egui::FontId::new(11.0_f32, theme::font_semibold()),
                    color: tp.muted_subtle(),
                    ..Default::default()
                },
            );
            job.append(
                preset.restraints,
                0.0_f32,
                egui::TextFormat {
                    font_id: egui::FontId::proportional(11.0_f32),
                    color: tp.muted_subtle(),
                    ..Default::default()
                },
            );
            ui.add(egui::Label::new(job).wrap());
            ui.add_space(2.0_f32);
            ui.label(
                RichText::new("Click to edit E0 seed portrait")
                    .size(11.0_f32)
                    .color(tp.muted_subtle()),
            );
        })
    } else if profile.trim().is_empty() {
        resp.on_hover_text(
            "Click Edit to author contrastive drives (↑) and restraints (↓) (required).",
        )
    } else {
        let preview = preview_seed_lines(profile);
        resp.on_hover_ui(move |ui| {
            let tp = theme::palette(ui);
            ui.set_max_width(320.0_f32);
            ui.add(egui::Label::new(RichText::new(&preview).size(12.0_f32).color(tp.text)).wrap());
            ui.add_space(2.0_f32);
            ui.label(
                RichText::new("Click to edit E0 seed portrait")
                    .size(11.0_f32)
                    .color(tp.muted_subtle()),
            );
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn render_collapsed_persona_tile(
    ui: &mut egui::Ui,
    idx: usize,
    persona: &PersonaDraft,
    slug_id: &str,
    vault_entry: Option<&ai_personas::neural::vault::VaultSummary>,
    reuse_persona_vault: bool,
    tile_w: f32,
    row_has_model: bool,
    can_remove: bool,
    provider_route: ProviderRoute,
    p: theme::Palette,
    dark: bool,
    toggle_expand: &mut Option<usize>,
    remove: &mut Option<usize>,
) {
    let color = neural::persona_color(slug_id);
    let card_fill = p
        .panel
        .lerp_to_gamma(color, if dark { 0.045_f32 } else { 0.028_f32 });
    let ink = p.ink_on(color, card_fill);
    let display_name = persona_display_name(persona, idx);
    let preset = preset_for_profile(&persona.profile);
    let needs_seed = persona.profile.trim().is_empty();
    let border_col = if needs_seed {
        p.border_for(theme::ACCENT)
    } else {
        p.border
    };
    let model_override = (!matches!(
        provider_route,
        ProviderRoute::LocalLlm | ProviderRoute::ColabCli | ProviderRoute::Acp
    ) && !persona.model.trim().is_empty())
    .then_some(persona.model.trim());

    ui.vertical(|ui| {
        ui.set_width(tile_w);
        ui.push_id(idx, |ui| {
            let card = egui::Frame::new()
                .fill(card_fill)
                .stroke(egui::Stroke::new(1.0_f32, border_col))
                .corner_radius(8)
                .inner_margin(egui::Margin {
                    left: 11,
                    right: 8,
                    top: 7,
                    bottom: 7,
                })
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 4.0_f32;

                    // Row 1: 24px unborn E0 sigil + Name & temperament + compact Edit / × controls
                    let row1_h = 24.0_f32;
                    let row1_w = ui.available_width().max(1.0_f32);
                    ui.allocate_ui_with_layout(
                        egui::vec2(row1_w, row1_h),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0_f32;
                            let (mark, mark_resp) = ui.allocate_exact_size(
                                egui::Vec2::splat(24.0_f32),
                                egui::Sense::click(),
                            );
                            let crystal_spec =
                                seeded_crystal_spec(slug_id, persona.profile.trim(), 0);
                            design::persona_sigil(ui, mark, &persona.name, color, &crystal_spec);
                            if mark_resp
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(
                                    "Unborn E0 seed silhouette — literal 18→12 E1 compass is forged behind the Curtain of Birth before seeing any brief, then this seed retires to archive. Click to edit seed.",
                                )
                                .clicked()
                            {
                                *toggle_expand = Some(idx);
                            }

                            let rest_w = ui.available_width().max(1.0_f32);
                            ui.allocate_ui_with_layout(
                                egui::vec2(rest_w, row1_h),
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 2.0_f32;
                                    if can_remove {
                                        let (close_rect, close_resp) = ui.allocate_exact_size(
                                            egui::vec2(22.0_f32, 22.0_f32),
                                            egui::Sense::click(),
                                        );
                                        let close_vis = ui.style().interact(&close_resp);
                                        if close_resp.hovered() || close_resp.has_focus() {
                                            ui.painter().rect_filled(
                                                close_rect,
                                                5,
                                                close_vis.weak_bg_fill,
                                            );
                                        }
                                        if close_resp.has_focus() {
                                            ui.painter().rect_stroke(
                                                close_rect,
                                                5,
                                                egui::Stroke::new(1.0_f32, p.accent),
                                                egui::StrokeKind::Inside,
                                            );
                                        }
                                        let close_col =
                                            if close_resp.hovered() || close_resp.has_focus() {
                                                close_vis.fg_stroke.color
                                            } else {
                                                p.muted
                                            };
                                        theme::paint_icon(
                                            ui.painter(),
                                            close_rect.shrink(4.5_f32),
                                            theme::Icon::Close,
                                            close_col,
                                        );
                                        close_resp.widget_info(|| {
                                            egui::WidgetInfo::labeled(
                                                egui::WidgetType::Button,
                                                ui.is_enabled(),
                                                "Remove persona",
                                            )
                                        });
                                        if close_resp
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text("Remove persona")
                                            .clicked()
                                        {
                                            *remove = Some(idx);
                                        }
                                    }

                                    let edit_resp = ui
                                        .scope(|ui| {
                                            ui.spacing_mut().button_padding =
                                                egui::vec2(6.0_f32, 2.0_f32);
                                            ui.spacing_mut().interact_size.y = 22.0_f32;
                                            let w = &mut ui.visuals_mut().widgets;
                                            w.inactive.fg_stroke =
                                                egui::Stroke::new(1.0_f32, p.muted);
                                            w.hovered.weak_bg_fill = p.hover;
                                            w.hovered.bg_fill = p.hover;
                                            w.hovered.bg_stroke =
                                                egui::Stroke::new(1.0_f32, p.hairline);
                                            w.hovered.fg_stroke =
                                                egui::Stroke::new(1.0_f32, p.text);
                                            w.active.weak_bg_fill = p.selection;
                                            w.active.bg_fill = p.selection;
                                            w.active.bg_stroke =
                                                egui::Stroke::new(1.0_f32, p.border);
                                            w.active.fg_stroke =
                                                egui::Stroke::new(1.0_f32, p.text);
                                            ui.add(
                                                egui::Button::new(design::medium("Edit", 12.0_f32))
                                                    .frame_when_inactive(false)
                                                    .wrap_mode(egui::TextWrapMode::Extend),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        })
                                        .inner
                                        .on_hover_text(
                                            "Expand to edit starting character or swap temperament",
                                        );
                                    if edit_resp.clicked() {
                                        *toggle_expand = Some(idx);
                                    }

                                    if let Some(v) = vault_entry {
                                        let v_tone = if reuse_persona_vault {
                                            p.teal
                                        } else {
                                            p.muted
                                        };
                                        design::pill_tag(
                                            ui,
                                            &format!("VAULT E{}", v.epoch),
                                            v_tone,
                                            true,
                                            false,
                                        )
                                        .on_hover_text(format!(
                                            "Saved in Studio Vault ({} · Epoch {}). Enable \"Reuse evolved personas from Studio Vault\" to carry this compass forward.",
                                            v.label, v.epoch
                                        ));
                                    }

                                    ui.add_space(4.0_f32);
                                    let name_w = ui.available_width().max(1.0_f32);
                                    ui.allocate_ui_with_layout(
                                        egui::vec2(name_w, row1_h),
                                        egui::Layout::left_to_right(egui::Align::Center),
                                        |ui| {
                                            let mut title_job = egui::text::LayoutJob::default();
                                            title_job.append(
                                                &display_name,
                                                0.0_f32,
                                                egui::TextFormat {
                                                    font_id: egui::FontId::new(
                                                        13.5_f32,
                                                        theme::font_semibold(),
                                                    ),
                                                    color: p.text,
                                                    ..Default::default()
                                                },
                                            );
                                            let (tag_text, tag_col) = if let Some(preset) = preset {
                                                (preset.temperament, ink)
                                            } else if needs_seed {
                                                ("Needs seed", p.ink_on(theme::ACCENT, card_fill))
                                            } else {
                                                ("Custom", ink)
                                            };
                                            title_job.append(
                                                tag_text,
                                                7.0_f32,
                                                egui::TextFormat {
                                                    font_id: egui::FontId::new(
                                                        11.0_f32,
                                                        theme::font_medium(),
                                                    ),
                                                    color: tag_col,
                                                    valign: egui::Align::Center,
                                                    ..Default::default()
                                                },
                                            );
                                            let name_resp = ui
                                                .add(
                                                    egui::Label::new(title_job)
                                                        .truncate()
                                                        .selectable(false)
                                                        .sense(egui::Sense::click()),
                                                )
                                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                                            let name_resp = show_persona_tile_hover(
                                                name_resp,
                                                &display_name,
                                                preset,
                                                &persona.profile,
                                                color,
                                            );
                                            if name_resp.clicked() {
                                                *toggle_expand = Some(idx);
                                            }
                                        },
                                    );
                                },
                            );
                        },
                    );

                    // Row 2: single clean 1-line drive tags (built-ins) or elided custom summary
                    if let Some(preset) = preset {
                        let mut sub_job = egui::text::LayoutJob::default();
                        sub_job.append(
                            "↑ ",
                            0.0_f32,
                            egui::TextFormat {
                                font_id: egui::FontId::new(11.0_f32, theme::font_semibold()),
                                color: ink,
                                valign: egui::Align::Center,
                                ..Default::default()
                            },
                        );
                        sub_job.append(
                            preset.drives,
                            0.0_f32,
                            egui::TextFormat {
                                font_id: egui::FontId::proportional(11.5_f32),
                                color: p.muted,
                                ..Default::default()
                            },
                        );
                        let sub_resp = ui
                            .add(
                                egui::Label::new(sub_job)
                                    .truncate()
                                    .selectable(false)
                                    .sense(egui::Sense::click()),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        let sub_resp = show_persona_tile_hover(
                            sub_resp,
                            &display_name,
                            Some(preset),
                            &persona.profile,
                            color,
                        );
                        if sub_resp.clicked() {
                            *toggle_expand = Some(idx);
                        }
                    } else {
                        let (text, col) = if needs_seed {
                            (
                                "Click Edit to author drives (↑) and restraints (↓) (required)."
                                    .to_owned(),
                                p.ink_on(theme::ACCENT, card_fill),
                            )
                        } else {
                            (preview_seed_lines(&persona.profile), p.muted)
                        };
                        let sub_resp = ui
                            .add(
                                egui::Label::new(RichText::new(text).size(11.5_f32).color(col))
                                    .truncate()
                                    .selectable(false)
                                    .sense(egui::Sense::click()),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        let sub_resp = show_persona_tile_hover(
                            sub_resp,
                            &display_name,
                            None,
                            &persona.profile,
                            color,
                        );
                        if sub_resp.clicked() {
                            *toggle_expand = Some(idx);
                        }
                    }

                    if let Some(model) = model_override {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("Model: {model}"))
                                    .monospace()
                                    .size(10.5_f32)
                                    .color(p.muted_subtle()),
                            )
                            .truncate(),
                        );
                    } else if row_has_model {
                        ui.add(
                            egui::Label::new(
                                RichText::new("Model: workspace default")
                                    .monospace()
                                    .size(10.5_f32)
                                    .color(p.muted_subtle()),
                            )
                            .truncate(),
                        );
                    }
                });
            let rect = card.response.rect;
            if rect.height() > 18.0_f32 {
                let bar = egui::Rect::from_min_max(
                    egui::Pos2::new(rect.left() + 2.0_f32, rect.top() + 7.0_f32),
                    egui::Pos2::new(rect.left() + 4.5_f32, rect.bottom() - 7.0_f32),
                );
                ui.painter().rect_filled(bar, 2, ink);
            }
        });
    });
}

#[allow(clippy::too_many_arguments)]
fn render_full_persona_card(
    ui: &mut egui::Ui,
    i: usize,
    persona: &mut PersonaDraft,
    slug_id: &str,
    vault_entry: Option<&ai_personas::neural::vault::VaultSummary>,
    reuse_persona_vault: bool,
    is_expanded: bool,
    can_remove: bool,
    provider_route: ProviderRoute,
    openrouter_free_only: bool,
    openrouter_models_ref: Option<&Vec<Value>>,
    p: theme::Palette,
    dark: bool,
    toggle_expand: &mut Option<usize>,
    remove: &mut Option<usize>,
) {
    let color = neural::persona_color(slug_id);
    let card_fill = p.panel.lerp_to_gamma(
        color,
        if is_expanded {
            if dark { 0.09_f32 } else { 0.055_f32 }
        } else if dark {
            0.045_f32
        } else {
            0.028_f32
        },
    );
    let ink = p.ink_on(color, card_fill);
    let border_col = if is_expanded {
        p.border
            .lerp_to_gamma(color, if dark { 0.45_f32 } else { 0.36_f32 })
    } else {
        p.border
    };

    ui.push_id(i, |ui| {
        let card = egui::Frame::new()
            .fill(card_fill)
            .stroke(egui::Stroke::new(1.0_f32, border_col))
            .corner_radius(9)
            .inner_margin(egui::Margin {
                left: 14,
                right: 12,
                top: 9,
                bottom: 9,
            })
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_top(|ui| {
                    let (mark, mark_resp) =
                        ui.allocate_exact_size(egui::Vec2::splat(52.0_f32), egui::Sense::click());
                    let crystal_spec = seeded_crystal_spec(slug_id, persona.profile.trim(), 0);
                    design::persona_sigil(ui, mark, &persona.name, color, &crystal_spec);
                    if mark_resp
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(
                            "Unborn E0 seed silhouette — literal 18→12 E1 compass is forged behind the Curtain of Birth before seeing any brief, then this seed retires to archive. Click to edit seed.",
                        )
                        .clicked()
                    {
                        *toggle_expand = Some(i);
                    }

                    ui.add_space(6.0_f32);
                    ui.vertical(|ui| {
                        ui.set_width(ui.available_width());
                        // Row 1: Editable name + temperament tag on left; Edit seed toggle + quiet × on right
                        let header_row = egui::vec2(
                            ui.available_width().max(1.0_f32),
                            ui.spacing().interact_size.y.max(26.0_f32),
                        );
                        ui.allocate_ui_with_layout(
                            header_row,
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 4.0_f32;
                                if can_remove
                                    && theme::icon_button(ui, theme::Icon::Close, "Remove persona")
                                        .clicked()
                                {
                                    *remove = Some(i);
                                }
                                let toggle_lbl = if is_expanded {
                                    "Done ▴"
                                } else {
                                    "Edit seed ▾"
                                };
                                if theme::ghost_btn(ui, toggle_lbl)
                                    .on_hover_text(if is_expanded {
                                        "Collapse starting character editor"
                                    } else {
                                        "Expand to edit starting character or swap temperament"
                                    })
                                    .clicked()
                                {
                                    *toggle_expand = Some(i);
                                }
                                if let Some(v) = vault_entry {
                                    let v_tone = if reuse_persona_vault {
                                        p.teal
                                    } else {
                                        p.muted
                                    };
                                    design::pill_tag(
                                        ui,
                                        &format!("VAULT E{}", v.epoch),
                                        v_tone,
                                        true,
                                        false,
                                    )
                                    .on_hover_text(format!(
                                        "Saved in Studio Vault ({} · Epoch {}). Enable \"Reuse evolved personas from Studio Vault\" to carry this compass forward.",
                                        v.label, v.epoch
                                    ));
                                }
                                let left_w = ui.available_width().max(1.0_f32);
                                ui.allocate_ui_with_layout(
                                    egui::vec2(left_w, header_row.y),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 7.0_f32;
                                        let name_w = (left_w * 0.56_f32)
                                            .clamp(64.0_f32, 180.0_f32)
                                            .min((left_w - 8.0_f32).max(40.0_f32));
                                        ui.add(
                                            egui::TextEdit::singleline(&mut persona.name)
                                                .font(egui::FontId::proportional(theme::BODY_TEXT))
                                                .hint_text(format!("Persona {}", i + 1))
                                                .desired_width(name_w),
                                        );
                                        if let Some(preset) = preset_for_profile(&persona.profile) {
                                            design::pill_tag(
                                                ui,
                                                preset.temperament,
                                                color,
                                                true,
                                                false,
                                            );
                                        } else if persona.profile.trim().is_empty() {
                                            design::pill_tag(
                                                ui,
                                                "Needs seed",
                                                theme::ACCENT,
                                                true,
                                                true,
                                            );
                                        } else {
                                            design::pill_tag(ui, "Custom", color, true, false);
                                        }
                                    },
                                );
                            },
                        );

                        // Row 2 (collapsed): contrastive bipolar drives & restraints (zero allocation for built-ins)
                        if !is_expanded {
                            ui.add_space(2.0_f32);
                            if let Some(preset) = preset_for_profile(&persona.profile) {
                                let mut job = egui::text::LayoutJob::default();
                                job.append(
                                    preset.summary,
                                    0.0_f32,
                                    egui::TextFormat {
                                        font_id: egui::FontId::proportional(12.0_f32),
                                        color: p.muted,
                                        ..Default::default()
                                    },
                                );
                                job.append(
                                    "\n↑ ",
                                    0.0_f32,
                                    egui::TextFormat {
                                        font_id: egui::FontId::new(11.0_f32, theme::font_semibold()),
                                        color: p.ink_on(color, card_fill),
                                        ..Default::default()
                                    },
                                );
                                job.append(
                                    preset.drives,
                                    0.0_f32,
                                    egui::TextFormat {
                                        font_id: egui::FontId::proportional(11.0_f32),
                                        color: p.text.lerp_to_gamma(p.muted, 0.25_f32),
                                        ..Default::default()
                                    },
                                );
                                job.append(
                                    "   ↓ ",
                                    0.0_f32,
                                    egui::TextFormat {
                                        font_id: egui::FontId::new(11.0_f32, theme::font_semibold()),
                                        color: p.muted_subtle(),
                                        ..Default::default()
                                    },
                                );
                                job.append(
                                    preset.restraints,
                                    0.0_f32,
                                    egui::TextFormat {
                                        font_id: egui::FontId::proportional(11.0_f32),
                                        color: p.muted_subtle(),
                                        ..Default::default()
                                    },
                                );
                                let prev_resp = ui
                                    .add(
                                        egui::Label::new(job)
                                            .wrap()
                                            .selectable(false)
                                            .sense(egui::Sense::click()),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text("Click to edit E0 seed portrait");
                                if prev_resp.clicked() {
                                    *toggle_expand = Some(i);
                                }
                            } else {
                                let preview = preview_seed_lines(&persona.profile);
                                let (text, col) = if preview.is_empty() {
                                    (
                                        "Click Edit seed to author contrastive drives (↑) and restraints (↓) (required)."
                                            .to_owned(),
                                        p.ink_on(theme::ACCENT, card_fill),
                                    )
                                } else {
                                    (preview, p.muted)
                                };
                                let prev_resp = ui
                                    .add(
                                        egui::Label::new(
                                            RichText::new(text).size(12.0_f32).color(col),
                                        )
                                        .wrap()
                                        .selectable(false)
                                        .sense(egui::Sense::click()),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text("Click to edit E0 seed portrait");
                                if prev_resp.clicked() {
                                    *toggle_expand = Some(i);
                                }
                            }
                            if !matches!(
                                provider_route,
                                ProviderRoute::LocalLlm | ProviderRoute::ColabCli | ProviderRoute::Acp
                            ) && !persona.model.trim().is_empty()
                            {
                                ui.add_space(2.0_f32);
                                ui.label(
                                    RichText::new(format!("Model: {}", persona.model.trim()))
                                        .monospace()
                                        .size(11.0_f32)
                                        .color(p.muted),
                                );
                            }
                        }
                    });
                });

                // Expanded progressive-disclosure drawer: seed prose + temperament swap + optional model
                if is_expanded {
                    ui.add_space(8.0_f32);
                    design::divider_h(ui);
                    ui.add_space(7.0_f32);
                    let char_label = ui
                        .horizontal(|ui| {
                            let label = ui.label(
                                design::semibold("Starting character", 12.5_f32).color(p.text),
                            );
                            design::action_at_right(ui, |ui| {
                                ui.spacing_mut().item_spacing.x = 8.0_f32;
                                ui.menu_button(
                                    RichText::new("Swap temperament ▾")
                                        .size(11.5_f32)
                                        .color(p.muted),
                                    |ui| {
                                        egui::Frame::new()
                                            .inner_margin(egui::Margin::symmetric(8, 4))
                                            .show(ui, |ui| {
                                                ui.with_layout(
                                                    egui::Layout::top_down(egui::Align::LEFT),
                                                    |ui| {
                                                        ui.set_min_width(336.0_f32);
                                                        ui.label(
                                                            RichText::new(
                                                                "Swap this slot to a built-in temperament seed",
                                                            )
                                                            .size(11.0_f32)
                                                            .color(p.muted),
                                                        );
                                                        ui.add_space(4.0_f32);
                                                        for preset in TEMPERAMENT_PRESETS {
                                                            let active = persona.profile.trim()
                                                                == preset.profile;
                                                            let preset_hue = neural::persona_color(
                                                                &slugify_persona_name(preset.name),
                                                            );
                                                            let preset_ink = p.ink(preset_hue);
                                                            let title = if active {
                                                                format!(
                                                                    "✓ {} · {}",
                                                                    preset.name, preset.temperament
                                                                )
                                                            } else {
                                                                format!(
                                                                    "{} · {}",
                                                                    preset.name, preset.temperament
                                                                )
                                                            };
                                                            if ui
                                                                .selectable_label(
                                                                    active,
                                                                    design::semibold(
                                                                        &title, 12.5_f32,
                                                                    )
                                                                    .color(if active {
                                                                        p.text
                                                                    } else {
                                                                        preset_ink
                                                                    }),
                                                                )
                                                                .on_hover_cursor(
                                                                    egui::CursorIcon::PointingHand,
                                                                )
                                                                .clicked()
                                                            {
                                                                persona.name =
                                                                    preset.name.to_owned();
                                                                persona.profile =
                                                                    preset.profile.to_owned();
                                                                ui.close();
                                                            }
                                                            ui.label(
                                                                RichText::new(preset.traits)
                                                                    .size(11.0_f32)
                                                                    .color(p.muted),
                                                            );
                                                            ui.add_space(3.0_f32);
                                                        }
                                                    },
                                                );
                                            });
                                    },
                                )
                                .response
                                .on_hover_cursor(egui::CursorIcon::PointingHand);

                                let trimmed_len = persona.profile.trim().chars().count();
                                if trimmed_len == 0 {
                                    ui.label(
                                        RichText::new("Required")
                                            .size(11.5_f32)
                                            .color(p.ink_on(theme::ACCENT, card_fill)),
                                    );
                                } else {
                                    let char_noun =
                                        if trimmed_len == 1 { "char" } else { "chars" };
                                    ui.label(
                                        RichText::new(format!(
                                            "id: {slug_id} · {trimmed_len} {char_noun}"
                                        ))
                                        .size(11.5_f32)
                                        .color(p.muted),
                                    );
                                }
                            });
                            label
                        })
                        .inner;
                    ui.add_space(4.0_f32);
                    ui.add(
                        egui::TextEdit::multiline(&mut persona.profile)
                            .font(egui::FontId::proportional(theme::BODY_TEXT))
                            .desired_rows(4)
                            .desired_width(f32::INFINITY)
                            .hint_text(
                                "Describe their traits, temperament, voice, and behavioral tendencies.",
                            ),
                    )
                    .labelled_by(char_label.id);

                    if provider_route == ProviderRoute::ColabCli {
                        ui.add_space(6.0_f32);
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "Google Colab serves one shared active model for the workspace.",
                                )
                                .size(11.5_f32)
                                .color(p.muted),
                            )
                            .wrap(),
                        );
                    } else if !matches!(
                        provider_route,
                        ProviderRoute::LocalLlm | ProviderRoute::Acp
                    ) && (provider_route == ProviderRoute::OpenRouter
                        || !persona.model.trim().is_empty())
                    {
                        ui.add_space(6.0_f32);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new("Model (optional)")
                                    .size(12.0_f32)
                                    .color(p.muted),
                            );
                            if let Some(models) = openrouter_models_ref.filter(|m| !m.is_empty()) {
                                let selected = if persona.model.trim().is_empty() {
                                    "Workspace default"
                                } else {
                                    persona.model.trim()
                                };
                                egui::ComboBox::from_id_salt(("persona-model", i))
                                    .selected_text(selected)
                                    .width(240.0_f32)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(
                                            &mut persona.model,
                                            String::new(),
                                            "Workspace default",
                                        );
                                        for choice in models {
                                            if openrouter_free_only && choice["is_free"] != true {
                                                continue;
                                            }
                                            if let Some(slug) = choice["slug"].as_str() {
                                                let label = if choice["is_free"] == true {
                                                    format!("[FREE] {slug}")
                                                } else {
                                                    slug.to_owned()
                                                };
                                                ui.selectable_value(
                                                    &mut persona.model,
                                                    slug.to_owned(),
                                                    label,
                                                );
                                            }
                                        }
                                    });
                            }
                            ui.add(
                                egui::TextEdit::singleline(&mut persona.model)
                                    .font(egui::FontId::proportional(theme::BODY_TEXT))
                                    .hint_text("Inherit workspace default model")
                                    .desired_width(210.0_f32),
                            );
                        });
                    }
                }
            });
        let rect = card.response.rect;
        if rect.height() > 22.0_f32 {
            let bar = egui::Rect::from_min_max(
                egui::Pos2::new(rect.left() + 2.0_f32, rect.top() + 8.0_f32),
                egui::Pos2::new(rect.left() + 4.5_f32, rect.bottom() - 8.0_f32),
            );
            ui.painter().rect_filled(bar, 2, ink);
        }
    });
}

fn preview_seed_lines(raw: &str) -> String {
    let compact: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    const MAX_CHARS: usize = 148;
    if compact.chars().count() <= MAX_CHARS {
        compact
    } else {
        let mut out: String = compact.chars().take(MAX_CHARS).collect();
        if let Some(pos) = out.rfind(' ') {
            if pos > MAX_CHARS / 2 {
                out.truncate(pos);
            }
        }
        out.push('…');
        out
    }
}

struct SetupProgress {
    ensemble_ready: bool,
    connection_ready: bool,
    workspace_ready: bool,
    missing: Vec<Cow<'static, str>>,
}

impl Drop for App {
    fn drop(&mut self) {
        self.cancellation.cancel();
        self.openrouter_cancel.store(true, Ordering::Release);
        if self.local_llm.busy_pulling {
            self.local_llm.cancel_pull();
        }
        if self.colab.is_starting() {
            self.colab.cancel_start();
        }
    }
}

impl eframe::App for App {
    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        self.cancellation.cancel();
        self.openrouter_cancel.store(true, Ordering::Release);
        self.pending_create_after_local_llm = false;
        if self.local_llm.busy_pulling {
            self.local_llm.cancel_pull();
        }
        if self.colab.is_starting() {
            self.colab.cancel_start();
        }
        if let Some(mut workspace) = self.workspace.take() {
            workspace.on_exit(gl);
            drop(workspace);
        }
        ai_personas::local_llm::runtime::stop_if_owned_by_pid(std::process::id());
        let _ = ai_personas::colab_cli::runtime::stop_if_owned_by_pid(std::process::id());
    }
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if self.signal_close.swap(false, Ordering::AcqRel) {
            self.cancellation.cancel();
            self.openrouter_cancel.store(true, Ordering::Release);
            self.pending_create_after_local_llm = false;
            if self.local_llm.busy_pulling {
                self.local_llm.cancel_pull();
            }
            if self.colab.is_starting() {
                self.colab.cancel_start();
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        self.drain(ctx);
        if let Some(reader) = &self.library_read {
            match reader.try_recv() {
                Ok(saved) => {
                    self.library_totals = LibraryTotals::from_saved(&saved);
                    self.saved = saved;
                    self.library_gen = self.library_gen.wrapping_add(1);
                    self.library_hovered_studio = None;
                    self.library_read = None;
                    self.library_loaded = true;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.library_read = None;
                    self.library_loaded = true;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(workspace) = &mut self.workspace {
            workspace.update(ctx, frame);
            if let Some(next_root) = workspace.switch_workspace.take() {
                workspace.on_exit(self.gl.as_deref());
                self.workspace = None;
                self.open(ctx, next_root);
                return;
            }
            if workspace.show_library {
                ctx.send_viewport_cmd(egui::ViewportCommand::Title("Persona Studio".into()));
                workspace.on_exit(self.gl.as_deref());
                self.workspace = None;
                self.library_loaded = false;
                self.library_read = Some(read_library(ctx, Arc::clone(&self.library_cache)));
                self.create_mode = false;
                self.was_create_mode = false;
                self.pending_create_after_local_llm = false;
                self.local_llm_needs_probe = true;
                self.local_llm.server_status = None;
                self.colab_needs_probe = true;
                self.error = None;
                self.codex_models_hint = None;
                self.library_dark = ctx.style().visuals.dark_mode;
                save_theme_preference(self.library_dark);
                theme::apply(ctx, self.library_dark, ctx.zoom_factor());
            }
            return;
        }
        if !self.create_mode && !self.busy {
            self.ensure_library_loaded(ctx);
        }
        if (self.create_mode && self.provider_route == ProviderRoute::LocalLlm)
            || self.local_llm.busy_pulling
            || self.local_llm.busy_stopping
            || self.local_llm.busy_searching
        {
            let _ = self.local_llm.poll(ctx);
        }
        if (self.create_mode && self.provider_route == ProviderRoute::ColabCli)
            || self.colab.is_busy()
        {
            let _ = self.colab.poll(ctx);
        }
        if self.create_mode && self.fabric.poll() {
            ctx.request_repaint();
        }
        if self.pending_create_after_local_llm && !self.local_llm.busy_pulling {
            self.pending_create_after_local_llm = false;
            if !self.closing
                && self.create_mode
                && self.provider_route == ProviderRoute::LocalLlm
                && self.local_llm.error.is_none()
                && self.local_llm.is_selected_running()
            {
                self.create_now(ctx, false);
            }
        }
        if ctx.input(|i| i.viewport().close_requested())
            && (self.busy
                || self.local_llm.busy_pulling
                || self.colab.is_starting()
                || self.colab.is_stopping())
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            if !self.closing {
                self.closing = true;
                self.pending_create_after_local_llm = false;
                self.cancellation.cancel();
                self.openrouter_cancel.store(true, Ordering::Release);
                if self.local_llm.busy_pulling {
                    self.local_llm.cancel_pull();
                }
                if self.colab.is_starting() {
                    self.colab.cancel_start();
                }
            }
        }
        if self.closing
            && !self.busy
            && !self.local_llm.busy_pulling
            && !self.colab.is_starting()
            && !self.colab.is_stopping()
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        self.llm_tracker.bind_repaint_ctx(ctx);
        // `poll()` runs before `self.library(ctx)` renders on this same frame, and
        // background tracker workers already call `request_repaint_of(ROOT)` on arrival.
        let _ = self.llm_tracker.poll(false, self.show_global_tracker);
        let _timing = super::timings::frame(ctx, frame);
        self.library(ctx);
        if self.was_create_mode && !self.create_mode {
            self.was_create_mode = false;
            self.ensure_library_loaded(ctx);
            self.pending_create_after_local_llm = false;
            if self.local_llm.busy_pulling {
                self.local_llm.cancel_pull();
            }
            if self.colab.is_starting() {
                self.colab.cancel_start();
            }
        }
    }
}

impl App {
    fn connection_status(&mut self, ui: &mut egui::Ui) {
        let p = theme::palette(ui);
        let mut dismiss_error = false;
        if let Some(error) = &self.error {
            let err_fill = p.wash(theme::CORAL);
            let err_ink = p.ink_on(theme::CORAL, err_fill);
            egui::Frame::new()
                .fill(err_fill)
                .stroke(egui::Stroke::new(1.0_f32, p.border_for(theme::CORAL)))
                .corner_radius(8)
                .inner_margin(egui::Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if theme::ghost_btn(ui, "Dismiss").clicked() {
                                dismiss_error = true;
                            }
                            ui.with_layout(
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(error.as_str())
                                                .size(13.5_f32)
                                                .color(err_ink),
                                        )
                                        .wrap(),
                                    );
                                },
                            );
                        });
                    });
                });
            ui.add_space(8.0_f32);
        }
        if dismiss_error {
            self.error = None;
        }
        let login_url = ["url", "auth_url", "verification_url"]
            .into_iter()
            .find_map(|key| self.login_event[key].as_str())
            .filter(|url| url.starts_with("https://"))
            .map(str::to_owned);
        let login_code = self.login_event["user_code"]
            .as_str()
            .or(self.login_event["code"].as_str())
            .map(str::to_owned);
        if self.closing || self.busy || login_url.is_some() || login_code.is_some() {
            egui::Frame::new()
                .fill(p.panel)
                .stroke(egui::Stroke::new(1.0_f32, p.border))
                .corner_radius(8)
                .inner_margin(egui::Margin::symmetric(14, 10))
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    if self.closing {
                        let msg = if self.local_llm.busy_pulling {
                            "Closing… cancelling active Local LLM download / startup…"
                        } else if self.colab.is_starting() {
                            "Closing… cancelling active Google Colab provisioning…"
                        } else if self.colab.is_stopping() {
                            "Closing… waiting for Google Colab VM release to finish…"
                        } else if self.cancellable {
                            "Closing… cancelling active connection…"
                        } else {
                            "Closing… waiting for current workspace operation to finish safely…"
                        };
                        ui.horizontal_wrapped(|ui| {
                            design::inline_calm_spinner(ui, 14.0_f32, p.ink(theme::ACCENT));
                            ui.label(design::semibold(msg, 13.5_f32).color(p.ink(theme::ACCENT)));
                        });
                    } else if self.busy {
                        ui.horizontal_wrapped(|ui| {
                            design::inline_calm_spinner(ui, 14.0_f32, p.accent);
                            ui.label(design::semibold("Working…", 13.5_f32).color(p.text));
                            if self.cancellable && ui.button("Cancel connection").clicked() {
                                self.cancellation.cancel();
                                self.openrouter_cancel.store(true, Ordering::Release);
                                if self.local_llm.busy_pulling {
                                    self.local_llm.cancel_pull();
                                }
                                if self.colab.is_starting() {
                                    self.colab.cancel_start();
                                }
                            }
                        });
                    }
                    if let Some(url) = &login_url {
                        ui.hyperlink_to("Open sign-in", url.as_str());
                    }
                    if let Some(code) = &login_code {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0_f32;
                            ui.label(RichText::new("Code:").size(13.0_f32).color(p.muted));
                            ui.label(
                                design::mono_bold(code.as_str(), 14.0_f32).color(p.ink(p.accent)),
                            );
                            let copy_id = ui.id().with(("device-code-copy", code.as_str()));
                            let now = ui.input(|i| i.time);
                            let copied_at = ui.ctx().data(|d| d.get_temp::<f64>(copy_id));
                            let just_copied =
                                copied_at.is_some_and(|t| now >= t && (now - t) < 1.5_f64);
                            if let Some(t) =
                                copied_at.filter(|&t| now >= t && (now - t) < 1.5_f64)
                            {
                                let remaining_ms =
                                    ((1.5_f64 - (now - t)).max(0.05_f64) * 1000.0_f64).ceil()
                                        as u64;
                                ui.ctx().request_repaint_after(
                                    std::time::Duration::from_millis(remaining_ms),
                                );
                            }
                            if ui
                                .small_button(if just_copied { "Copied" } else { "Copy code" })
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text("Copy device sign-in code to clipboard")
                                .clicked()
                            {
                                ui.ctx().copy_text(code.clone());
                                ui.ctx().data_mut(|d| d.insert_temp(copy_id, now));
                            }
                        });
                    }
                });
            ui.add_space(8.0_f32);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_workspace_paths_rejects_empty_file_same_and_nested() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state = dir.path().join("state");
        let work = dir.path().join("work");
        let file = dir.path().join("regular.txt");
        std::fs::write(&file, b"hello").expect("write file");

        assert!(validate_workspace_paths("", work.to_str().unwrap()).is_err());
        assert!(validate_workspace_paths("   ", work.to_str().unwrap()).is_err());
        assert!(validate_workspace_paths(state.to_str().unwrap(), "").is_err());
        assert!(validate_workspace_paths(file.to_str().unwrap(), work.to_str().unwrap()).is_err());
        assert!(validate_workspace_paths(state.to_str().unwrap(), file.to_str().unwrap()).is_err());
        assert!(
            validate_workspace_paths(state.to_str().unwrap(), state.to_str().unwrap()).is_err()
        );
        let nested = state.join("sub");
        assert!(
            validate_workspace_paths(state.to_str().unwrap(), nested.to_str().unwrap()).is_err()
        );
        assert!(
            validate_workspace_paths(nested.to_str().unwrap(), state.to_str().unwrap()).is_err()
        );
        assert!(
            validate_workspace_paths(state.to_str().unwrap(), work.to_str().unwrap()).is_ok()
        );
    }

    #[test]
    fn clean_brief_preview_handles_atx_headings() {
        assert_eq!(clean_brief_preview("   "), None);
        assert_eq!(
            clean_brief_preview("## Launch Plan ##\nShip v1"),
            Some("Launch Plan — Ship v1".to_owned())
        );
    }
}
