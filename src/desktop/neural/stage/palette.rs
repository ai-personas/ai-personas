//! ⌘K Command & Jump Palette: jump to any persona, work, outcome, delivery,
//! or urgent need (sets Focus), or invoke Stage commands without menus.
use super::{
    model::{clip, outcome_is_withdrawn, Need, NeedKind, NowState, StageModel},
    state_color,
    stream::DockMode,
    Action, Actions, Focus, Tool, View,
};
use crate::desktop::{design, document, fmt::contains_ascii_ci, theme};
use eframe::egui::{
    self, Color32, CornerRadius, FontId, Pos2, Rect, RichText, Shape, Stroke, StrokeKind,
};
use std::{borrow::Cow, collections::BTreeSet, sync::Arc};

pub(crate) const SHORTCUT: egui::KeyboardShortcut =
    egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::K);
const INPUT: &str = "stage-palette-input";
const MAX_RESULTS: usize = 64;
const UNFILTERED_NEEDS_QUOTA: usize = 8;
const UNFILTERED_PERSONAS_QUOTA: usize = 12;
const UNFILTERED_WORKS_QUOTA: usize = 6;
const UNFILTERED_DELIVERIES_QUOTA: usize = 10;
const UNFILTERED_OUTCOMES_QUOTA: usize = 8;

const TEAL: Color32 = Color32::from_rgb(103, 198, 185);
const CORAL: Color32 = Color32::from_rgb(237, 133, 130);

#[derive(Clone, Copy)]
enum DisplayItem {
    Section {
        category: Category,
        has_divider: bool,
    },
    Row(usize),
}

struct SearchCache {
    generation: u64,
    is_running: bool,
    is_globally_paused: bool,
    is_admission_paused: bool,
    is_globally_canceled: bool,
    query: String,
    rows: Vec<Row>,
    items: Vec<DisplayItem>,
    row_display_idx: Vec<usize>,
    total_matches: usize,
}

#[derive(Default)]
pub(crate) struct State {
    pub open: bool,
    was_open: bool,
    query: String,
    cursor: usize,
    last_scroll_y: f32,
    last_viewport_h: f32,
    cache: Option<SearchCache>,
}

impl State {
    pub(crate) fn toggle(&mut self) {
        self.open = !self.open;
        self.was_open = false;
        self.query.clear();
        self.cursor = 0;
        self.last_scroll_y = 0.0_f32;
    }

    fn ensure_cache(&mut self, view: &View) {
        let generation = view.model.records_generation;
        let is_running = view.model.pulse.runner;
        let is_globally_paused = is_workspace_globally_paused(view.model);
        let is_admission_paused = is_scope_held(view.model, "admission");
        let is_globally_canceled = is_workspace_globally_canceled(view.model);
        if self.cache.as_ref().is_some_and(|c| {
            c.generation == generation
                && c.is_running == is_running
                && c.is_globally_paused == is_globally_paused
                && c.is_admission_paused == is_admission_paused
                && c.is_globally_canceled == is_globally_canceled
                && c.query == self.query
        }) {
            return;
        }
        let (rows, total_matches) = build_results(view, &self.query);
        let mut items = Vec::with_capacity(rows.len() + 6);
        let mut row_display_idx = Vec::with_capacity(rows.len());
        let mut prev_cat: Option<Category> = None;
        for (idx, row) in rows.iter().enumerate() {
            if prev_cat != Some(row.category) {
                items.push(DisplayItem::Section {
                    category: row.category,
                    has_divider: prev_cat.is_some(),
                });
                prev_cat = Some(row.category);
            }
            row_display_idx.push(items.len());
            items.push(DisplayItem::Row(idx));
        }
        self.cache = Some(SearchCache {
            generation,
            is_running,
            is_globally_paused,
            is_admission_paused,
            is_globally_canceled,
            query: self.query.clone(),
            rows,
            items,
            row_display_idx,
            total_matches,
        });
    }
}

#[derive(Clone)]
enum Pick {
    Focus(Focus),
    Act(Action),
    FocusAndAct(Focus, Action),
}

#[derive(Clone, Copy)]
enum StatusTone {
    State(NowState),
    Green,
    Teal,
    Amber,
    Coral,
    Muted,
}

impl StatusTone {
    fn color(self, p: theme::Palette) -> Color32 {
        match self {
            Self::State(s) => state_color(s, p),
            Self::Green => theme::GREEN,
            Self::Teal => TEAL,
            Self::Amber => p.amber,
            Self::Coral => CORAL,
            Self::Muted => p.muted,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Category {
    Persona,
    Work,
    Outcome,
    Delivery,
    Need,
    Command,
}

impl Category {
    fn section_label(self) -> &'static str {
        match self {
            Self::Need => "Needs you",
            Self::Persona => "Personas",
            Self::Work => "Works",
            Self::Delivery => "Deliveries",
            Self::Outcome => "Outcomes",
            Self::Command => "Commands",
        }
    }
}

struct Row {
    category: Category,
    persona_id: Option<String>,
    dot: Option<Color32>,
    title: String,
    status: Option<(String, StatusTone)>,
    detail: String,
    shortcut: Option<&'static str>,
    pick: Pick,
}

#[derive(Clone, Copy)]
enum CommandKind {
    NewBrief,
    AmendBrief,
    NewConversation,
    NewPersona,
    InviteToWork,
    Find,
    Run,
    FinishRun,
    Pause,
    Drain,
    CancelGlobal,
    ResumeAll,
    DockLiveAndChanges,
    DockFlowAndOutputs,
    ToggleFlowStage,
    DockDeltaSequence,
    ToggleDeltaStage,
    DockRawLog,
    Inbox,
    CommandBench,
    Artifacts,
    FileViewer,
    Agreements,
    Responsibilities,
    PersonaProfile,
    Relationships,
    CharacterLab,
    CharacterAtlas,
    Usage,
    Settings,
    Library,
    OperatorDesk,
    ToggleTheme,
}

const COMMANDS: &[(&str, &str, &str, CommandKind)] = &[
    ("New brief…", "brief task work create start", "Start a new work brief", CommandKind::NewBrief),
    ("Amend active brief…", "amend edit update brief revise", "Revise the current brief", CommandKind::AmendBrief),
    ("Evening Tea (New conversation)…", "evening tea social chat talk room", "Open a shared social conversation", CommandKind::NewConversation),
    ("New persona…", "add create person character", "Create a new persona", CommandKind::NewPersona),
    ("Invite persona to work…", "invite colleague peer join add work", "Bring a colleague into active work", CommandKind::InviteToWork),
    ("Search workspace text…", "find grep search text", "Full-text search", CommandKind::Find),
    ("Run workspace", "start follow play go", "Follow live workspace activity", CommandKind::Run),
    ("Finish run", "stop end finish", "Ask active run to settle", CommandKind::FinishRun),
    ("Pause scheduling", "hold pause stop breaker", "Hold global scheduling (in-flight calls settle)", CommandKind::Pause),
    ("Drain (pause new calls)", "drain admission pause new calls", "Stop admitting new calls while in-flight work settles", CommandKind::Drain),
    ("Cancel all scheduling", "cancel abort emergency stop breaker", "Cancel global scheduling and abort in-flight work", CommandKind::CancelGlobal),
    ("Wake / Resume personas…", "wake resume stopped continue", "Request fresh decisions", CommandKind::ResumeAll),
    ("Live & Changes dock", "live minds stream changes dock bottom", "Open Live & Changes dock", CommandKind::DockLiveAndChanges),
    ("Flow & Outputs dock", "flow outputs relay terminal command", "Open Flow & Outputs live relay dock", CommandKind::DockFlowAndOutputs),
    ("Expand Flow & Outputs", "expand flow outputs relay stage", "Expand Flow & Outputs visual relay diagram in-place", CommandKind::ToggleFlowStage),
    ("Visual Delta Sequence", "delta diff visual sequence filmstrip changes", "Open Visual Delta Sequence dock", CommandKind::DockDeltaSequence),
    ("Expand Visual Delta Stage", "expand visual delta diff stage canvas compare", "Toggle full visual delta on Stage", CommandKind::ToggleDeltaStage),
    ("Raw Activity Log", "raw activity log timeline events history", "Open Raw Activity Log dock", CommandKind::DockRawLog),
    (
        "Inbox / Needs you",
        "inbox needs you requests replies human messages",
        "Review open requests, messages, and items needing you",
        CommandKind::Inbox,
    ),
    (
        "Command bench",
        "command bench terminal shell run install receipts",
        "Run commands, install tools, and inspect command receipts",
        CommandKind::CommandBench,
    ),
    ("Files & artifacts", "artifacts library assets files", "Browse workspace files", CommandKind::Artifacts),
    ("File viewer…", "open file preview viewer", "Open a file preview", CommandKind::FileViewer),
    ("Agreement book", "agreement consensus terms endorse", "Inspect shared work agreements", CommandKind::Agreements),
    ("Responsibilities", "outcomes commitments handoff duties", "Inspect work outcomes and ownership", CommandKind::Responsibilities),
    (
        "Persona Profile",
        "persona profile identity summary briefs packages files origin",
        "Inspect a persona's profile, briefs, deliveries, and files",
        CommandKind::PersonaProfile,
    ),
    (
        "Relationships / Inter-Persona Flow",
        "relationships inter-persona flow connections correspondence map peers",
        "Inspect inter-persona correspondence, handoffs, and relationship map",
        CommandKind::Relationships,
    ),
    (
        "Character Lab",
        "character lab personality traits voice psychology evaluation",
        "Inspect and shape persona character, traits, and evolution",
        CommandKind::CharacterLab,
    ),
    ("Character Atlas", "map characters atlas", "Explore persona characters", CommandKind::CharacterAtlas),
    (
        "LLM API Tracker & Economics",
        "tokens cost usage spend quota 429 cache cloud gpu credits oauth",
        "Live per-task & global tokens, cache hits, quotas, and hypothetical API/hosting economics",
        CommandKind::Usage,
    ),
    (
        "Settings…",
        "provider model preferences config local llm connection openrouter huggingface",
        "Workspace & model settings",
        CommandKind::Settings,
    ),
    ("Switch workspace…", "library workspace switch open", "Open workspace library", CommandKind::Library),
    ("Operator desk…", "another desk operator window", "Open another operator desk", CommandKind::OperatorDesk),
    ("Toggle theme", "dark light graphite paper appearance", "Switch Graphite / Paper", CommandKind::ToggleTheme),
];

fn command_action(kind: CommandKind) -> Action {
    match kind {
        CommandKind::NewBrief => Action::NewBrief,
        CommandKind::AmendBrief => Action::AmendBrief,
        CommandKind::NewConversation => Action::NewConversation,
        CommandKind::NewPersona => Action::NewPersona,
        CommandKind::InviteToWork => Action::InviteToWork {
            work: None,
            persona: None,
        },
        CommandKind::Find => Action::Find,
        CommandKind::Run => Action::Run,
        CommandKind::FinishRun => Action::FinishRun,
        CommandKind::Pause => Action::Pause,
        CommandKind::Drain => Action::Drain,
        CommandKind::CancelGlobal => Action::CancelGlobal,
        CommandKind::ResumeAll => Action::ResumeAll,
        CommandKind::DockLiveAndChanges => Action::OpenDockMode(DockMode::LiveAndChanges),
        CommandKind::DockFlowAndOutputs => Action::OpenDockMode(DockMode::FlowAndOutputs),
        CommandKind::ToggleFlowStage => Action::ToggleFlowStage,
        CommandKind::DockDeltaSequence => Action::OpenDockMode(DockMode::DeltaSequence),
        CommandKind::ToggleDeltaStage => Action::ToggleDeltaStage,
        CommandKind::DockRawLog => Action::OpenDockMode(DockMode::RawLog),
        CommandKind::Inbox => Action::OpenTool(Tool::Inbox),
        CommandKind::CommandBench => Action::CommandBench,
        CommandKind::Artifacts => Action::OpenTool(Tool::Artifacts),
        CommandKind::FileViewer => Action::FileViewer,
        CommandKind::Agreements => Action::OpenTool(Tool::Agreements),
        CommandKind::Responsibilities => Action::OpenTool(Tool::Responsibilities),
        CommandKind::PersonaProfile => Action::OpenTool(Tool::Profile),
        CommandKind::Relationships => Action::OpenRelationships,
        CommandKind::CharacterLab => Action::OpenTool(Tool::Character),
        CommandKind::CharacterAtlas => Action::OpenTool(Tool::Atlas),
        CommandKind::Usage => Action::OpenTool(Tool::Usage),
        CommandKind::Settings => Action::Settings,
        CommandKind::Library => Action::Library,
        CommandKind::OperatorDesk => Action::OperatorDesk,
        CommandKind::ToggleTheme => Action::ToggleTheme,
    }
}

fn command_shortcut(kind: CommandKind) -> Option<&'static str> {
    match kind {
        CommandKind::Find => Some(if cfg!(target_os = "macos") {
            "⌘F"
        } else {
            "Ctrl+F"
        }),
        CommandKind::FileViewer => Some(if cfg!(target_os = "macos") {
            "⌘O"
        } else {
            "Ctrl+O"
        }),
        _ => None,
    }
}

fn is_scope_held(model: &StageModel, scope: &str) -> bool {
    model
        .needs
        .iter()
        .any(|n| n.kind == NeedKind::Paused && n.reference == scope)
}

fn is_workspace_globally_paused(model: &StageModel) -> bool {
    is_scope_held(model, "global")
}

fn is_workspace_globally_canceled(model: &StageModel) -> bool {
    model.needs.iter().any(|n| {
        n.kind == NeedKind::Paused && n.reference == "global" && n.title.ends_with("canceled")
    })
}

fn is_dock_mode_command(kind: CommandKind) -> bool {
    matches!(
        kind,
        CommandKind::DockLiveAndChanges
            | CommandKind::DockFlowAndOutputs
            | CommandKind::ToggleFlowStage
            | CommandKind::DockDeltaSequence
            | CommandKind::ToggleDeltaStage
            | CommandKind::DockRawLog
    )
}

fn command_available(
    action: &Action,
    has_open_work: bool,
    is_running: bool,
    is_globally_paused: bool,
    is_admission_paused: bool,
    is_globally_canceled: bool,
) -> bool {
    match action {
        Action::AmendBrief | Action::ResumeAll | Action::InviteToWork { .. } => has_open_work,
        Action::Run => has_open_work && !is_running,
        Action::FinishRun => is_running,
        Action::Pause => !is_globally_paused,
        Action::Drain => !is_admission_paused && !is_globally_paused,
        Action::CancelGlobal => !is_globally_canceled,
        _ => true,
    }
}

fn title_case_status(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for (idx, word) in raw.split_whitespace().enumerate() {
        if idx > 0 {
            out.push(' ');
        }
        if word.eq_ignore_ascii_case("ok") {
            out.push_str("OK");
            continue;
        }
        let mut chars = word.chars();
        if let Some(first) = chars.next() {
            for ch in first.to_uppercase() {
                out.push(ch);
            }
            for ch in chars {
                for lc in ch.to_lowercase() {
                    out.push(lc);
                }
            }
        }
    }
    out
}

fn need_title(model: &StageModel, n: &Need) -> String {
    match n.kind {
        NeedKind::Paused => {
            if n.reference == "global" {
                "Resume all scheduling".to_owned()
            } else if n.reference == "admission" {
                "Resume new calls".to_owned()
            } else if let Some(id) = n.persona.as_deref().filter(|id| !id.is_empty()) {
                clip(&format!("Resume {}", model.label(id)), 54)
            } else if let Some(w) = n.work.as_deref().filter(|w| !w.is_empty()) {
                clip(&format!("Resume {}", model.work_title(w)), 54)
            } else {
                let fallback = if n.reference.is_empty() {
                    n.title.trim().to_owned()
                } else {
                    n.reference.replace(':', " ")
                };
                if fallback.is_empty() {
                    "Resume scheduling".to_owned()
                } else {
                    clip(&format!("Resume {fallback}"), 54)
                }
            }
        }
        NeedKind::UncertainEffect => {
            if let Some(id) = n.persona.as_deref().filter(|id| !id.is_empty()) {
                clip(&format!("{} · uncertain · {}", model.label(id), n.title), 54)
            } else {
                clip(&format!("Uncertain · {}", n.title), 54)
            }
        }
        NeedKind::RejectionLoop { count, .. } => {
            if let Some(id) = n.persona.as_deref().filter(|id| !id.is_empty()) {
                clip(&format!("{} · {} rejected", model.label(id), count), 54)
            } else {
                clip(&n.title, 54)
            }
        }
        NeedKind::UnownedOutcome => clip(&format!("Unowned · {}", n.title), 54),
        NeedKind::Request | NeedKind::Review => clip(&n.title, 54),
    }
}

fn build_results(view: &View, query: &str) -> (Vec<Row>, usize) {
    let model = view.model;
    let trimmed = query.trim();
    let query_lower = (!trimmed.is_ascii()).then(|| trimmed.to_lowercase());
    let search = query_lower.as_deref().unwrap_or(trimmed);
    let tokens: Vec<&str> = search.split_whitespace().collect();
    let empty_query = tokens.is_empty();
    let matches_query = |fields: &[&str]| -> bool {
        empty_query
            || tokens.iter().all(|&tok| {
                if tok.is_ascii() {
                    fields.iter().any(|&f| contains_ascii_ci(f, tok))
                } else {
                    fields.iter().any(|&f| f.to_lowercase().contains(tok))
                }
            })
    };

    let has_open_work = model.works.iter().any(|w| w.is_open());
    let is_running = model.pulse.runner;
    let is_globally_paused = is_workspace_globally_paused(model);
    let is_admission_paused = is_scope_held(model, "admission");
    let is_globally_canceled = is_workspace_globally_canceled(model);
    let available_commands = COMMANDS
        .iter()
        .filter(|&&(_, _, _, kind)| {
            (!empty_query || !is_dock_mode_command(kind))
                && command_available(
                    &command_action(kind),
                    has_open_work,
                    is_running,
                    is_globally_paused,
                    is_admission_paused,
                    is_globally_canceled,
                )
        })
        .count();

    let mut total_matches = if empty_query {
        model.urgent_needs().count()
            + model.personas.len()
            + model.works.len()
            + model.deliveries.len()
            + model.outcomes.len()
            + available_commands
    } else {
        0
    };
    let mut rows: Vec<Row> = Vec::with_capacity(if empty_query {
        total_matches.min(MAX_RESULTS)
    } else {
        MAX_RESULTS.min(16)
    });

    // 1. Urgent Needs (unfiltered quota: up to 8): friendly paused labels and operator blockers.
    let mut listed_need_deliveries: BTreeSet<&str> = BTreeSet::new();
    if !empty_query || rows.len() < MAX_RESULTS {
        let mut added = 0usize;
        for n in model.urgent_needs() {
            if empty_query && (added >= UNFILTERED_NEEDS_QUOTA || rows.len() >= MAX_RESULTS) {
                break;
            }
            let persona_id = n
                .persona
                .as_deref()
                .filter(|id| !id.is_empty() && model.persona(id).is_some());
            let work_id = n
                .work
                .as_deref()
                .filter(|id| !id.is_empty() && model.work(id).is_some());
            let who = persona_id.map(|id| model.label(id));
            let kind_label = match n.kind {
                NeedKind::Request => "Request",
                NeedKind::Paused => {
                    if n.title.ends_with("canceled") {
                        "Canceled"
                    } else {
                        "Paused"
                    }
                }
                NeedKind::UncertainEffect => "Uncertain",
                NeedKind::RejectionLoop { .. } => "Rejected",
                NeedKind::UnownedOutcome => "Unowned",
                NeedKind::Review => "Review",
            };
            let title = need_title(model, n);
            if matches_query(&[
                &title,
                &n.title,
                &n.detail,
                &n.reference,
                who.unwrap_or(""),
                kind_label,
                "needs",
                "urgent",
            ]) {
                if !empty_query {
                    total_matches += 1;
                }
                if rows.len() < MAX_RESULTS {
                    let status_tone = match n.kind {
                        NeedKind::Request | NeedKind::UnownedOutcome => StatusTone::Amber,
                        NeedKind::Paused
                        | NeedKind::UncertainEffect
                        | NeedKind::RejectionLoop { .. } => StatusTone::Coral,
                        NeedKind::Review => StatusTone::Teal,
                    };
                    let detail = if matches!(
                        n.kind,
                        NeedKind::Paused | NeedKind::UncertainEffect | NeedKind::RejectionLoop { .. }
                    ) {
                        if n.detail.is_empty() {
                            String::new()
                        } else {
                            clip(&n.detail, 48)
                        }
                    } else if n.kind == NeedKind::Review {
                        let summary = if let Some(d) = model.delivery(&n.reference) {
                            if !d.artifacts.is_empty() {
                                let file_word = if d.artifacts.len() == 1 {
                                    "file"
                                } else {
                                    "files"
                                };
                                if d.remaining.is_empty() {
                                    format!("{} {file_word}", d.artifacts.len())
                                } else {
                                    format!(
                                        "{} {file_word} · {} left",
                                        d.artifacts.len(),
                                        d.remaining.len()
                                    )
                                }
                            } else if !d.remaining.is_empty() {
                                format!("{} left", d.remaining.len())
                            } else if d.scope == "claimed_complete" || d.scope == "complete" {
                                "complete".to_owned()
                            } else {
                                d.scope.replace('_', " ")
                            }
                        } else {
                            let compact = n
                                .detail
                                .split(" · ")
                                .filter(|part| *part != "0 remaining")
                                .map(|part| {
                                    if let Some(num) = part
                                        .strip_suffix(" artifacts")
                                        .or_else(|| part.strip_suffix(" artifact"))
                                    {
                                        if num == "1" {
                                            Cow::Borrowed("1 file")
                                        } else {
                                            Cow::Owned(format!("{num} files"))
                                        }
                                    } else {
                                        Cow::Borrowed(part)
                                    }
                                })
                                .collect::<Vec<Cow<'_, str>>>()
                                .join(" · ");
                            clip(&compact, 40)
                        };
                        match (who, summary.is_empty()) {
                            (Some(who), false) => format!("{who} · {summary}"),
                            (Some(who), true) => who.to_owned(),
                            (None, false) => summary,
                            (None, true) => String::new(),
                        }
                    } else {
                        match (who, n.detail.is_empty()) {
                            (Some(who), false) => format!("{who} · {}", clip(&n.detail, 40)),
                            (Some(who), true) => who.to_owned(),
                            (None, false) => clip(&n.detail, 48),
                            (None, true) => String::new(),
                        }
                    };
                    let pick = match n.kind {
                        NeedKind::Request => Pick::Focus(Focus::Request(n.reference.clone())),
                        NeedKind::Review => {
                            listed_need_deliveries.insert(n.reference.as_str());
                            Pick::Focus(Focus::Delivery(n.reference.clone()))
                        }
                        NeedKind::UncertainEffect => {
                            if let Some(pid) = persona_id {
                                Pick::Focus(Focus::Persona(pid.to_owned()))
                            } else if let Some(wid) = work_id {
                                Pick::Focus(Focus::Work(wid.to_owned()))
                            } else {
                                Pick::Focus(Focus::None)
                            }
                        }
                        NeedKind::UnownedOutcome => Pick::Focus(Focus::Outcome(n.reference.clone())),
                        NeedKind::RejectionLoop { seq, .. } => match (persona_id, seq) {
                            (Some(pid), Some(rej_seq)) => Pick::FocusAndAct(
                                Focus::Persona(pid.to_owned()),
                                Action::OpenRejection(rej_seq),
                            ),
                            (Some(pid), None) => Pick::Focus(Focus::Persona(pid.to_owned())),
                            (None, Some(rej_seq)) => Pick::Act(Action::OpenRejection(rej_seq)),
                            (None, None) => Pick::Focus(Focus::None),
                        },
                        NeedKind::Paused => {
                            let enable = Action::Enable(n.reference.clone());
                            if let Some(pid) = persona_id {
                                Pick::FocusAndAct(Focus::Persona(pid.to_owned()), enable)
                            } else if let Some(wid) = work_id {
                                Pick::FocusAndAct(Focus::Work(wid.to_owned()), enable)
                            } else {
                                Pick::Act(enable)
                            }
                        }
                    };
                    rows.push(Row {
                        category: Category::Need,
                        persona_id: None,
                        dot: persona_id.map(|id| view.color(id)),
                        title,
                        status: Some((kind_label.to_owned(), status_tone)),
                        detail,
                        shortcut: None,
                        pick,
                    });
                    added += 1;
                }
            }
        }
    }
    if empty_query && !listed_need_deliveries.is_empty() {
        let dup_deliveries = model
            .deliveries
            .iter()
            .filter(|d| listed_need_deliveries.contains(d.reference.as_str()))
            .count();
        total_matches = total_matches.saturating_sub(dup_deliveries);
    }

    // 2. Personas (unfiltered quota: up to 12): colored dot + name + live state + clipped doing.
    if !empty_query || rows.len() < MAX_RESULTS {
        let mut added = 0usize;
        for person in &model.personas {
            if empty_query && (added >= UNFILTERED_PERSONAS_QUOTA || rows.len() >= MAX_RESULTS) {
                break;
            }
            let state_label = person.state.label();
            if matches_query(&[
                &person.label,
                &person.id,
                state_label,
                &person.doing,
                "persona",
            ]) {
                if !empty_query {
                    total_matches += 1;
                }
                if rows.len() < MAX_RESULTS {
                    rows.push(Row {
                        category: Category::Persona,
                        persona_id: Some(person.id.clone()),
                        dot: Some(view.color(&person.id)),
                        title: clip(&person.label, 32),
                        status: Some((state_label.to_owned(), StatusTone::State(person.state))),
                        detail: document::excerpt(&person.doing, 56),
                        shortcut: None,
                        pick: Pick::Focus(Focus::Persona(person.id.clone())),
                    });
                    added += 1;
                }
            }
        }
    }

    // 3. Works (unfiltered quota: up to 6): title + member/delivery counts.
    if !empty_query || rows.len() < MAX_RESULTS {
        let mut added = 0usize;
        for w in &model.works {
            if empty_query && (added >= UNFILTERED_WORKS_QUOTA || rows.len() >= MAX_RESULTS) {
                break;
            }
            if matches_query(&[&w.title, &w.need, &w.id, &w.phase, "work", "brief"]) {
                if !empty_query {
                    total_matches += 1;
                }
                if rows.len() < MAX_RESULTS {
                    let people_word = if w.members.len() == 1 {
                        "persona"
                    } else {
                        "personas"
                    };
                    let deliv_word = if w.deliveries.len() == 1 {
                        "delivery"
                    } else {
                        "deliveries"
                    };
                    let mut detail = format!(
                        "{} {people_word} · {} {deliv_word}",
                        w.members.len(),
                        w.deliveries.len()
                    );
                    if !w.outcomes.is_empty() {
                        let out_word = if w.outcomes.len() == 1 {
                            "outcome"
                        } else {
                            "outcomes"
                        };
                        detail.push_str(&format!(" · {} {out_word}", w.outcomes.len()));
                    }
                    let status = (!w.is_open())
                        .then(|| (title_case_status(&w.phase.replace('_', " ")), StatusTone::Muted));
                    rows.push(Row {
                        category: Category::Work,
                        persona_id: None,
                        dot: None,
                        title: clip(&w.title, 54),
                        status,
                        detail,
                        shortcut: None,
                        pick: Pick::Focus(Focus::Work(w.id.clone())),
                    });
                    added += 1;
                }
            }
        }
    }

    // 4. Deliveries (unfiltered quota: up to 10): title + owner + non-redundant metadata.
    // Skip deliveries already surfaced above under "Needs you" so the same delivery is never listed twice.
    if !empty_query || rows.len() < MAX_RESULTS {
        let mut added = 0usize;
        let mut seen_delivery_refs: BTreeSet<&str> = BTreeSet::new();
        for d in &model.deliveries {
            if empty_query && (added >= UNFILTERED_DELIVERIES_QUOTA || rows.len() >= MAX_RESULTS) {
                break;
            }
            if listed_need_deliveries.contains(d.reference.as_str())
                || !seen_delivery_refs.insert(d.reference.as_str())
            {
                continue;
            }
            let owner_id = (!d.owner.is_empty()).then_some(d.owner.as_str());
            let owner_label = owner_id.map_or("Unknown", |id| model.label(id));
            let (status_text, status_tone): (Cow<'static, str>, StatusTone) =
                if d.checks_failed > 0 {
                    (Cow::Owned(format!("{} Failed", d.checks_failed)), StatusTone::Coral)
                } else {
                    match d.accepted {
                        Some(true) => (Cow::Borrowed("Accepted"), StatusTone::Green),
                        Some(false) => (Cow::Borrowed("Returned"), StatusTone::Coral),
                        None if d.checks > 0 => {
                            let check_word = if d.checks == 1 { "Check" } else { "Checks" };
                            (
                                Cow::Owned(format!("{} {check_word} OK", d.checks)),
                                StatusTone::Green,
                            )
                        }
                        None if d.reviewed => (Cow::Borrowed("Reviewed"), StatusTone::Muted),
                        None => (Cow::Borrowed("Unreviewed"), StatusTone::Amber),
                    }
                };
            if matches_query(&[
                &d.title,
                owner_label,
                &d.scope,
                &d.reference,
                status_text.as_ref(),
                "delivery",
            ]) {
                if !empty_query {
                    total_matches += 1;
                }
                if rows.len() < MAX_RESULTS {
                    let status_mentions_checks =
                        d.checks_failed > 0 || (d.accepted.is_none() && d.checks > 0);
                    let extra_summary = if d.checks_failed > 0 && d.checks > d.checks_failed {
                        let check_word = if d.checks == 1 { "check" } else { "checks" };
                        format!("{}/{} {check_word} failed", d.checks_failed, d.checks)
                    } else if !status_mentions_checks && d.checks > 0 {
                        let check_word = if d.checks == 1 { "check" } else { "checks" };
                        format!("{} {check_word} passed", d.checks)
                    } else if !d.artifacts.is_empty() {
                        let file_word = if d.artifacts.len() == 1 { "file" } else { "files" };
                        format!("{} {file_word}", d.artifacts.len())
                    } else if !d.work.is_empty() && model.works.len() > 1 {
                        clip(model.work_title(&d.work), 24)
                    } else if d.scope == "claimed_complete" || d.scope == "complete" {
                        "complete".to_owned()
                    } else {
                        d.scope.replace('_', " ")
                    };
                    let detail = if extra_summary.is_empty() {
                        owner_label.to_owned()
                    } else {
                        format!("{owner_label} · {extra_summary}")
                    };
                    rows.push(Row {
                        category: Category::Delivery,
                        persona_id: None,
                        dot: owner_id.map(|id| view.color(id)),
                        title: clip(&d.title, 50),
                        status: Some((status_text.into_owned(), status_tone)),
                        detail,
                        shortcut: None,
                        pick: Pick::Focus(Focus::Delivery(d.reference.clone())),
                    });
                    added += 1;
                }
            }
        }
    }

    // 5. Outcomes (unfiltered quota: up to 8): short title + owner + state.
    if !empty_query || rows.len() < MAX_RESULTS {
        let mut added = 0usize;
        for o in &model.outcomes {
            if empty_query && (added >= UNFILTERED_OUTCOMES_QUOTA || rows.len() >= MAX_RESULTS) {
                break;
            }
            let owner_id = (!o.owner.is_empty()).then_some(o.owner.as_str());
            let owner_label = owner_id.map_or("Unowned", |id| model.label(id));
            let state_raw = if outcome_is_withdrawn(o) {
                "withdrawn"
            } else if o.state.is_empty() {
                o.ownership_state.as_str()
            } else {
                o.state.as_str()
            };
            if matches_query(&[
                &o.short_title,
                &o.description,
                owner_label,
                state_raw,
                "outcome",
            ]) {
                if !empty_query {
                    total_matches += 1;
                }
                if rows.len() < MAX_RESULTS {
                    let title_src = if o.short_title.trim().is_empty() {
                        o.description.as_str()
                    } else {
                        o.short_title.as_str()
                    };
                    let state_label = match state_raw {
                        "claimed_complete" => "Complete".to_owned(),
                        other => title_case_status(&other.replace('_', " ")),
                    };
                    let state_tone = match state_raw {
                        "withdrawn" => StatusTone::Muted,
                        "claimed_complete" | "complete" | "done" | "accepted" => StatusTone::Green,
                        "ready_owner" | "in_progress" | "active" => StatusTone::Teal,
                        "waiting_owner" | "waiting" => StatusTone::Amber,
                        "unowned" | "gap" | "blocked" => StatusTone::Coral,
                        _ => StatusTone::Muted,
                    };
                    let detail = if !o.work.is_empty() && model.works.len() > 1 {
                        format!("{owner_label} · {}", clip(model.work_title(&o.work), 24))
                    } else {
                        owner_label.to_owned()
                    };
                    rows.push(Row {
                        category: Category::Outcome,
                        persona_id: None,
                        dot: owner_id.map(|id| view.color(id)),
                        title: clip(title_src, 52),
                        status: (!state_label.is_empty()).then_some((state_label, state_tone)),
                        detail,
                        shortcut: None,
                        pick: Pick::Focus(Focus::Outcome(o.reference.clone())),
                    });
                    added += 1;
                }
            }
        }
    }

    // 6. Commands (available commands included in unfiltered overview inside MAX_RESULTS).
    if !empty_query || rows.len() < MAX_RESULTS {
        for &(label, keys, desc, kind) in COMMANDS {
            if empty_query && is_dock_mode_command(kind) {
                continue;
            }
            let action = command_action(kind);
            if !command_available(
                &action,
                has_open_work,
                is_running,
                is_globally_paused,
                is_admission_paused,
                is_globally_canceled,
            ) {
                continue;
            }
            if empty_query && rows.len() >= MAX_RESULTS {
                break;
            }
            if matches_query(&[label, keys, desc, "command"]) {
                if !empty_query {
                    total_matches += 1;
                }
                if rows.len() < MAX_RESULTS {
                    rows.push(Row {
                        category: Category::Command,
                        persona_id: None,
                        dot: None,
                        title: label.to_owned(),
                        status: None,
                        detail: desc.to_owned(),
                        shortcut: command_shortcut(kind),
                        pick: Pick::Act(action),
                    });
                }
            }
        }
    }

    (rows, total_matches)
}

/// Paint the palette overlay when open. Returns `true` when the operator
/// picked a focus jump (so any open deep-tool sheet can close to reveal Stage).
pub(super) fn show(
    ctx: &egui::Context,
    view: &View,
    state: &mut State,
    focus: &mut Focus,
    actions: &mut Actions,
) -> bool {
    let input_id = egui::Id::new(INPUT);
    if !state.open {
        state.was_open = false;
        if ctx.memory(|m| m.has_focus(input_id)) {
            ctx.memory_mut(|m| m.surrender_focus(input_id));
        }
        return false;
    }
    let just_opened = !state.was_open;
    state.was_open = true;

    let find_shortcut = egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::F);
    let (enter, up, down, escape, switch_find_shortcut) = ctx.input_mut(|i| {
        (
            i.consume_key(egui::Modifiers::NONE, egui::Key::Enter),
            i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
            i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
            i.consume_key(egui::Modifiers::NONE, egui::Key::Escape),
            i.consume_shortcut(&find_shortcut),
        )
    });
    if escape {
        state.open = false;
        state.was_open = false;
        ctx.memory_mut(|m| m.surrender_focus(input_id));
        ctx.request_repaint();
        return false;
    }
    let mut switch_to_find = switch_find_shortcut;

    let dark = ctx.style().visuals.dark_mode;
    let p = theme::Palette::new(dark);

    state.ensure_cache(view);
    let row_count = state.cache.as_ref().map_or(0, |c| c.rows.len());

    let moved = up || down;
    let pointer_moved = ctx.input(|i| i.pointer.delta().length_sq() > 0.25_f32);
    if down && row_count > 0 {
        state.cursor = (state.cursor + 1).min(row_count - 1);
    }
    if up {
        state.cursor = state.cursor.saturating_sub(1);
    }
    state.cursor = state.cursor.min(row_count.saturating_sub(1));
    let mut chosen: Option<usize> = enter.then_some(state.cursor).filter(|_| row_count > 0);
    let mut hovered_cursor: Option<usize> = None;
    let mut close_clicked = false;

    let screen = ctx.content_rect();
    let tight = screen.width() < 420.0_f32 || screen.height() < 340.0_f32;
    let margin: i8 = if tight { 8 } else { 14 };
    let elevated_scrim = if dark {
        Color32::from_rgba_unmultiplied(7, 8, 11, 188)
    } else {
        Color32::from_rgba_unmultiplied(24, 21, 18, 86)
    };
    let modal_shadow = egui::Shadow {
        offset: [0, 18],
        blur: 44,
        spread: 4,
        color: Color32::from_black_alpha(if dark { 180 } else { 54 }),
    };
    let modal = egui::Modal::new(egui::Id::new("stage-palette"))
        .area(
            egui::Modal::default_area(egui::Id::new("stage-palette-area")).anchor(
                egui::Align2::CENTER_TOP,
                egui::vec2(
                    0.0_f32,
                    if tight {
                        6.0_f32
                    } else {
                        (screen.height() * 0.145_f32).clamp(116.0_f32, 164.0_f32)
                    },
                ),
            ),
        )
        .frame(
            egui::Frame::popup(&ctx.style())
                .fill(p.panel)
                .stroke(Stroke::new(1.0_f32, p.border_for(p.accent)))
                .corner_radius(CornerRadius::same(11))
                .inner_margin(egui::Margin::same(margin))
                .shadow(modal_shadow),
        )
        .backdrop_color(elevated_scrim)
        .show(ctx, |ui| {
            let modal_w = (screen.width() - 2.0_f32 * f32::from(margin) - 16.0_f32)
                .clamp(240.0_f32, 616.0_f32);
            ui.set_width(modal_w);
            ui.spacing_mut().item_spacing.y = if tight { 5.0_f32 } else { 7.0_f32 };

            // Unified Studio Modal Header (display sans-serif matching Workspace Find 1:1)
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 7.0_f32;
                ui.label(
                    design::semibold(
                        if tight { "Commands" } else { "Command & Jump" },
                        if tight { 14.5_f32 } else { 16.0_f32 },
                    )
                    .color(p.text),
                );
                if !tight {
                    if let Some(ws_leaf) = view
                        .root
                        .file_name()
                        .and_then(|n| n.to_str())
                        .filter(|s| !s.is_empty())
                    {
                        let slug_bg = p.field;
                        egui::Frame::new()
                            .fill(slug_bg)
                            .stroke(Stroke::new(0.75_f32, p.hairline))
                            .corner_radius(CornerRadius::same(4))
                            .inner_margin(egui::Margin::symmetric(6, 2))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(clip(ws_leaf, 22))
                                        .monospace()
                                        .size(10.0_f32)
                                        .color(p.muted),
                                );
                            });
                    }
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                    let esc_btn = egui::Button::new(
                        RichText::new("Esc")
                            .monospace()
                            .size(10.5_f32)
                            .color(p.muted),
                    )
                    .fill(p.field)
                    .stroke(Stroke::new(0.75_f32, p.border))
                    .corner_radius(CornerRadius::same(5))
                    .small();
                    if ui
                        .add(esc_btn)
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Close command palette (Esc)")
                        .clicked()
                    {
                        close_clicked = true;
                    }
                    if !tight {
                        let find_key = if cfg!(target_os = "macos") {
                            "⌘F"
                        } else {
                            "Ctrl+F"
                        };
                        let mut switch_job = egui::text::LayoutJob::default();
                        switch_job.append(
                            find_key,
                            0.0_f32,
                            egui::TextFormat::simple(FontId::monospace(10.0_f32), p.ink(p.accent)),
                        );
                        switch_job.append(
                            " Find",
                            0.0_f32,
                            egui::TextFormat::simple(
                                FontId::new(11.0_f32, theme::font_medium()),
                                p.muted,
                            ),
                        );
                        let find_btn = egui::Button::new(switch_job)
                            .fill(p.field)
                            .stroke(Stroke::new(0.75_f32, p.border))
                            .corner_radius(CornerRadius::same(5))
                            .small();
                        if ui
                            .add(find_btn)
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(format!("Switch to Workspace Find ({find_key})"))
                            .clicked()
                        {
                            switch_to_find = true;
                        }
                    }
                });
            });

            // Framed Precision Search Plate (input-only interior, matching Workspace Find 1:1)
            let mut query_changed = false;
            let input_has_focus = ctx.memory(|m| m.has_focus(input_id));
            let has_query = !state.query.is_empty();
            let search_plate_resp = egui::Frame::new()
                .fill(p.field)
                .stroke(Stroke::new(
                    if input_has_focus { 1.25_f32 } else { 0.85_f32 },
                    if input_has_focus { p.accent } else { p.border },
                ))
                .corner_radius(CornerRadius::same(7))
                .inner_margin(egui::Margin::symmetric(9, 6))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 7.0_f32;
                        let (icon_r, _) = ui.allocate_exact_size(
                            egui::vec2(14.0_f32, 14.0_f32),
                            egui::Sense::hover(),
                        );
                        theme::paint_icon(
                            ui.painter(),
                            icon_r,
                            theme::Icon::Search,
                            if input_has_focus { p.accent } else { p.muted },
                        );
                        let clear_reserve = if has_query { 26.0_f32 } else { 0.0_f32 };
                        let input_w = (ui.available_width() - clear_reserve).max(80.0_f32);
                        let input = ui.add(
                            egui::TextEdit::singleline(&mut state.query)
                                .id(input_id)
                                .frame(false)
                                .font(FontId::proportional(14.0_f32))
                                .hint_text(
                                    "Jump to persona, work, outcome, deliverable — or run a command…",
                                )
                                .desired_width(input_w),
                        );
                        if input.changed() {
                            query_changed = true;
                        }
                        if chosen.is_none() && !close_clicked && !switch_to_find {
                            input.request_focus();
                        }
                        if has_query {
                            let (cr, cresp) = ui.allocate_exact_size(
                                egui::vec2(22.0_f32, 22.0_f32),
                                egui::Sense::click(),
                            );
                            let cresp = cresp
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text("Clear search");
                            if cresp.hovered() || cresp.has_focus() {
                                ui.painter().circle_filled(
                                    cr.center(),
                                    10.0_f32,
                                    p.hover,
                                );
                            }
                            theme::paint_icon(
                                ui.painter(),
                                cr.shrink(5.5_f32),
                                theme::Icon::Close,
                                if cresp.hovered() { p.text } else { p.muted },
                            );
                            if cresp.clicked() {
                                state.query.clear();
                                query_changed = true;
                            }
                        }
                    });
                })
                .response;
            if input_has_focus {
                ui.painter().rect_stroke(
                    search_plate_resp.rect.expand(1.5_f32),
                    CornerRadius::same(8),
                    Stroke::new(
                        2.0_f32,
                        p.accent.gamma_multiply(if dark { 0.18_f32 } else { 0.13_f32 }),
                    ),
                    StrokeKind::Outside,
                );
            }
            if query_changed {
                state.cursor = 0;
                state.ensure_cache(view);
                let updated_len = state.cache.as_ref().map_or(0, |c| c.rows.len());
                chosen = enter.then_some(state.cursor).filter(|_| updated_len > 0);
            }

            let cursor = state.cursor;
            let last_scroll_y = state.last_scroll_y;
            let last_viewport_h = state.last_viewport_h;
            let reset_scroll = just_opened || query_changed || (moved && cursor == 0);
            let slot_h = 28.0_f32;
            let raw_max_h = 384.0_f32.min((screen.height() - 210.0_f32).max(140.0_f32));

            let (rows_len, total_matches, next_scroll_metrics) = {
                let query_tokens: Vec<&str> = state.query.split_whitespace().collect();
                let (rows, items, row_display_idx, total_matches): (
                    &[Row],
                    &[DisplayItem],
                    &[usize],
                    usize,
                ) = match state.cache.as_ref() {
                    Some(c) => (
                        c.rows.as_slice(),
                        c.items.as_slice(),
                        c.row_display_idx.as_slice(),
                        c.total_matches,
                    ),
                    None => (&[], &[], &[], 0),
                };

                let base_max_h = (raw_max_h / slot_h).floor().max(4.0_f32) * slot_h;
                let content_h = items.len() as f32 * slot_h;
                let mut target_h = content_h.min(base_max_h);
                let visible_slots = (target_h / slot_h).floor() as usize;
                if visible_slots > 1
                    && matches!(
                        items.get(visible_slots - 1),
                        Some(DisplayItem::Section { .. })
                    )
                {
                    let adjusted_slots =
                        if (visible_slots + 1) as f32 * slot_h <= screen.height() - 210.0_f32 {
                            visible_slots + 1
                        } else {
                            visible_slots - 1
                        };
                    let scroll_max_h = adjusted_slots as f32 * slot_h;
                    target_h = content_h.min(scroll_max_h);
                }

                let mut scroll = egui::ScrollArea::vertical()
                    .id_salt("stage-palette-rows")
                    .min_scrolled_height(target_h)
                    .max_height(target_h)
                    .scroll_bar_visibility(
                        egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded,
                    )
                    .auto_shrink([false, true]);
                if reset_scroll {
                    scroll = scroll.vertical_scroll_offset(0.0_f32);
                } else if moved && !items.is_empty() {
                    if let Some(&sel_slot) = row_display_idx.get(cursor) {
                        let sel_top = sel_slot as f32 * slot_h;
                        let sel_bot = sel_top + slot_h;
                        let vp_h = if last_viewport_h > slot_h {
                            last_viewport_h
                        } else {
                            target_h
                        };
                        if sel_top < last_scroll_y {
                            let target_y = if sel_slot > 0
                                && matches!(
                                    items.get(sel_slot - 1),
                                    Some(DisplayItem::Section { .. })
                                )
                            {
                                (sel_slot - 1) as f32 * slot_h
                            } else {
                                sel_top
                            };
                            scroll = scroll.vertical_scroll_offset(target_y);
                        } else if sel_bot > last_scroll_y + vp_h {
                            scroll = scroll.vertical_scroll_offset((sel_bot - vp_h).max(0.0_f32));
                        }
                    }
                }

                let scroll_metrics = if items.is_empty() {
                    ui.add_space(10.0_f32);
                    ui.horizontal(|ui| {
                        ui.add_space(6.0_f32);
                        ui.label(
                            RichText::new(
                                "No matching personas, works, outcomes, deliveries, or commands.",
                            )
                            .size(12.5_f32)
                            .color(p.muted),
                        );
                    });
                    ui.add_space(10.0_f32);
                    (0.0_f32, 0.0_f32)
                } else {
                    // Set item_spacing.y = 0 OUTSIDE show_rows so row_height_with_spacing == slot_h.
                    ui.scope(|ui| {
                        ui.spacing_mut().item_spacing.y = 0.0_f32;
                        ui.style_mut().interaction.selectable_labels = false;
                        let scroll_out =
                            scroll.show_rows(ui, slot_h, items.len(), |ui, visible_range| {
                                ui.spacing_mut().item_spacing.y = 0.0_f32;
                                ui.style_mut().interaction.selectable_labels = false;
                                for slot in visible_range {
                                    let Some(&item) = items.get(slot) else {
                                        continue;
                                    };
                                    match item {
                                        DisplayItem::Section {
                                            category,
                                            has_divider,
                                        } => {
                                            paint_section_header(
                                                ui,
                                                category,
                                                has_divider,
                                                slot_h,
                                                p,
                                            );
                                        }
                                        DisplayItem::Row(row_idx) => {
                                            let Some(row) = rows.get(row_idx) else {
                                                continue;
                                            };
                                            let selected = row_idx == cursor;
                                            let resp = paint_row(
                                                ui,
                                                view,
                                                row,
                                                &query_tokens,
                                                selected,
                                                slot_h,
                                                p,
                                                dark,
                                            );
                                            if !moved && pointer_moved && resp.hovered() {
                                                hovered_cursor = Some(row_idx);
                                            }
                                            if resp.clicked() {
                                                chosen = Some(row_idx);
                                            }
                                        }
                                    }
                                }
                            });
                        // Subtle guarded 14px bottom fade when more items overflow below the viewport.
                        let vp = scroll_out.inner_rect;
                        let hidden_below = scroll_out.state.offset.y + vp.height()
                            < scroll_out.content_size.y - 1.5_f32;
                        if hidden_below
                            && vp.is_finite()
                            && vp.is_positive()
                            && vp.height() >= slot_h
                            && vp.width() >= 16.0_f32
                        {
                            let fade_h = 14.0_f32.min(vp.height() * 0.25_f32);
                            let fade_r = Rect::from_min_max(
                                Pos2::new(vp.left(), vp.bottom() - fade_h),
                                vp.max,
                            );
                            if fade_r.is_finite() && fade_r.is_positive() {
                                let (r, g, b) = (p.panel.r(), p.panel.g(), p.panel.b());
                                let mid_y = fade_r.top() + fade_h * 0.5_f32;
                                let mid_col = Color32::from_rgba_unmultiplied(r, g, b, 52);
                                let bot_col = Color32::from_rgb(r, g, b);
                                let mut mesh = egui::Mesh::default();
                                mesh.reserve_vertices(6);
                                mesh.reserve_triangles(4);
                                mesh.colored_vertex(fade_r.left_top(), Color32::TRANSPARENT);
                                mesh.colored_vertex(fade_r.right_top(), Color32::TRANSPARENT);
                                mesh.colored_vertex(Pos2::new(fade_r.left(), mid_y), mid_col);
                                mesh.colored_vertex(Pos2::new(fade_r.right(), mid_y), mid_col);
                                mesh.colored_vertex(fade_r.left_bottom(), bot_col);
                                mesh.colored_vertex(fade_r.right_bottom(), bot_col);
                                mesh.add_triangle(0, 1, 3);
                                mesh.add_triangle(0, 3, 2);
                                mesh.add_triangle(2, 3, 5);
                                mesh.add_triangle(2, 5, 4);
                                ui.painter()
                                    .with_clip_rect(ui.clip_rect().intersect(vp))
                                    .add(Shape::mesh(mesh));
                            }
                        }
                        (scroll_out.state.offset.y, scroll_out.inner_rect.height())
                    })
                    .inner
                };
                (rows.len(), total_matches, scroll_metrics)
            };
            state.last_scroll_y = next_scroll_metrics.0;
            state.last_viewport_h = next_scroll_metrics.1;

            let (foot_line, _) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), 1.0_f32),
                egui::Sense::hover(),
            );
            ui.painter().line_segment(
                [
                    Pos2::new(foot_line.left(), foot_line.center().y),
                    Pos2::new(foot_line.right(), foot_line.center().y),
                ],
                Stroke::new(0.85_f32, p.hairline),
            );
            // Unified Modal Footer: `X of Y results` left, `[↑ ↓] Move · [↵] Run · [Esc] Close` right
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0_f32;
                let foot_col = p.muted;
                let dot_col = p.muted_subtle();
                let count_str = if rows_len == 0 {
                    "0 results".to_owned()
                } else if total_matches == 1 {
                    "1 of 1 result".to_owned()
                } else {
                    format!("{} of {total_matches} results", cursor + 1)
                };
                ui.label(design::mono_bold(count_str, 10.5_f32).color(foot_col));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                    if modal_w >= 340.0_f32 {
                        ui.label(design::medium("Close", 10.5_f32).color(foot_col));
                        design::paint_keycap(ui, "Esc", p);
                        ui.label(RichText::new("·").size(11.0_f32).color(dot_col));
                    }
                    ui.label(design::medium("Run", 10.5_f32).color(foot_col));
                    design::paint_keycap(ui, "↵", p);
                    ui.label(RichText::new("·").size(11.0_f32).color(dot_col));
                    ui.label(design::medium("Move", 10.5_f32).color(foot_col));
                    design::paint_keycap(ui, "↑ ↓", p);
                });
            });
        });

    let modal_rect = modal.response.rect;
    let modal_painter = ctx.layer_painter(modal.response.layer_id);
    modal_painter.rect_stroke(
        modal_rect.expand(2.5_f32),
        CornerRadius::same(13),
        Stroke::new(
            2.0_f32,
            p.accent.gamma_multiply(if dark { 0.14_f32 } else { 0.09_f32 }),
        ),
        StrokeKind::Outside,
    );
    modal_painter.rect_stroke(
        modal_rect.expand(0.5_f32),
        CornerRadius::same(11),
        Stroke::new(
            1.0_f32,
            p.ink(p.accent).gamma_multiply(if dark { 0.34_f32 } else { 0.24_f32 }),
        ),
        StrokeKind::Outside,
    );
    design::specimen_card_chrome(
        &modal_painter,
        modal_rect,
        11.0_f32,
        Some(p.accent),
        p,
        dark,
    );

    if let Some(idx) = hovered_cursor {
        if state.cursor != idx {
            state.cursor = idx;
            ctx.request_repaint();
        }
    }

    let dismissed_cleanly = close_clicked
        || (modal.should_close()
            && (!modal.backdrop_response.clicked()
                || ctx
                    .input(|i| i.pointer.interact_pos().or_else(|| i.pointer.latest_pos()))
                    .is_none_or(|pos| !modal_rect.contains(pos))));
    let mut should_close = dismissed_cleanly;
    let mut picked_focus = false;
    if switch_to_find {
        actions.push(Action::Find);
        should_close = true;
    } else {
        let picked = chosen
            .and_then(|i| state.cache.as_ref().and_then(|c| c.rows.get(i)))
            .map(|row| row.pick.clone());
        if let Some(pick) = picked {
            match pick {
                Pick::Focus(f) => {
                    *focus = f;
                    picked_focus = true;
                }
                Pick::Act(a) => actions.push(a),
                Pick::FocusAndAct(f, a) => {
                    *focus = f;
                    actions.push(a);
                    picked_focus = true;
                }
            }
            should_close = true;
        }
    }
    if should_close {
        state.open = false;
        state.was_open = false;
        ctx.memory_mut(|m| m.surrender_focus(input_id));
        ctx.request_repaint();
    }
    picked_focus
}

fn paint_section_header(
    ui: &mut egui::Ui,
    category: Category,
    has_divider: bool,
    slot_h: f32,
    p: theme::Palette,
) {
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), slot_h),
        egui::Sense::hover(),
    );
    let painter = ui.painter();
    if has_divider {
        let div_y = rect.top() + 5.5_f32;
        painter.line_segment(
            [
                Pos2::new(rect.left() + 6.0_f32, div_y),
                Pos2::new(rect.right() - 6.0_f32, div_y),
            ],
            Stroke::new(0.75_f32, p.hairline.gamma_multiply(0.85_f32)),
        );
    }
    let label_g = egui::WidgetText::from(design::caption(category.section_label(), p.muted))
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            (rect.width() - 12.0_f32).max(20.0_f32),
            egui::TextStyle::Small,
        );
    let text_y = if has_divider {
        rect.bottom() - label_g.size().y - 3.5_f32
    } else {
        rect.center().y - label_g.size().y * 0.5_f32 + 2.0_f32
    };
    painter.galley(Pos2::new(rect.left() + 6.0_f32, text_y), label_g, p.muted);
}

fn collect_match_ranges(text: &str, tokens: &[&str]) -> Vec<(usize, usize)> {
    if text.is_empty() || tokens.is_empty() {
        return Vec::new();
    }
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let mut lower_mapped: Option<(String, Vec<(usize, usize)>)> = None;
    for &tok in tokens {
        if tok.is_empty() {
            continue;
        }
        if text.is_ascii() && tok.is_ascii() {
            let hay = text.as_bytes();
            let ned = tok.as_bytes();
            let nlen = ned.len();
            if nlen <= hay.len() {
                let mut i = 0usize;
                while i + nlen <= hay.len() {
                    if hay[i..i + nlen].eq_ignore_ascii_case(ned) {
                        ranges.push((i, i + nlen));
                        i += nlen;
                    } else {
                        i += 1;
                    }
                }
            }
        } else {
            let tok_lower = tok.to_lowercase();
            if tok_lower.is_empty() {
                continue;
            }
            let (low, map) = lower_mapped.get_or_insert_with(|| {
                let mut s = String::with_capacity(text.len());
                let mut byte_map: Vec<(usize, usize)> = Vec::with_capacity(text.len());
                for (orig_start, ch) in text.char_indices() {
                    let orig_end = orig_start + ch.len_utf8();
                    for lc in ch.to_lowercase() {
                        let mut buf = [0u8; 4];
                        let enc = lc.encode_utf8(&mut buf);
                        for _ in 0..enc.len() {
                            byte_map.push((orig_start, orig_end));
                        }
                        s.push_str(enc);
                    }
                }
                (s, byte_map)
            });
            let mut pos = 0usize;
            while pos < low.len() {
                if let Some(rel) = low[pos..].find(&tok_lower) {
                    let m_start = pos + rel;
                    let m_end = m_start + tok_lower.len();
                    if m_start < map.len() && m_end > m_start && m_end <= map.len() {
                        let orig_s = map[m_start].0;
                        let orig_e = map[m_end - 1].1;
                        if orig_s < orig_e
                            && text.is_char_boundary(orig_s)
                            && text.is_char_boundary(orig_e)
                        {
                            ranges.push((orig_s, orig_e));
                        }
                    }
                    pos = m_end;
                } else {
                    break;
                }
            }
        }
    }
    if ranges.len() <= 1 {
        return ranges;
    }
    ranges.sort_unstable_by_key(|&(s, e)| (s, e));
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (s, e) in ranges {
        if let Some(last) = merged.last_mut() {
            if s <= last.1 {
                if e > last.1 {
                    last.1 = e;
                }
                continue;
            }
        }
        merged.push((s, e));
    }
    merged
}

#[allow(clippy::too_many_arguments)]
fn layout_highlighted_single_line(
    ui: &egui::Ui,
    text: &str,
    tokens: &[&str],
    max_width: f32,
    base_font: FontId,
    match_font: FontId,
    base_color: Color32,
    match_color: Color32,
    match_bg: Color32,
) -> Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob {
        wrap: egui::text::TextWrapping::truncate_at_width(max_width.max(1.0_f32)),
        ..Default::default()
    };
    let base_fmt = egui::TextFormat::simple(base_font, base_color);
    let ranges = collect_match_ranges(text, tokens);
    if ranges.is_empty() {
        job.append(text, 0.0_f32, base_fmt);
    } else {
        let mut match_fmt = egui::TextFormat::simple(match_font, match_color);
        match_fmt.background = match_bg;
        let mut cursor = 0usize;
        for (s, e) in ranges {
            if s > cursor {
                job.append(&text[cursor..s], 0.0_f32, base_fmt.clone());
            }
            if e > s {
                job.append(&text[s..e], 0.0_f32, match_fmt.clone());
            }
            cursor = e;
        }
        if cursor < text.len() {
            job.append(&text[cursor..], 0.0_f32, base_fmt);
        }
    }
    ui.painter().layout_job(job)
}

#[allow(clippy::too_many_arguments)]
fn paint_row(
    ui: &mut egui::Ui,
    view: &View,
    row: &Row,
    query_tokens: &[&str],
    selected: bool,
    row_h: f32,
    p: theme::Palette,
    dark: bool,
) -> egui::Response {
    let bg_slot = ui.painter().add(Shape::Noop);
    let base_bg = if selected { p.selection } else { p.panel };
    let resp = ui
        .allocate_ui_with_layout(
            egui::vec2(ui.available_width(), row_h),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_width(ui.available_width());
                ui.set_height(row_h);
                ui.spacing_mut().item_spacing.x = 7.0_f32;
                ui.add_space(6.0_f32);

                // Consistent 22px leading icon/dot gutter so text aligns on ONE vertical axis
                // across NEEDS YOU, PERSONAS, WORKS, DELIVERIES, OUTCOMES, and COMMANDS.
                let (gutter_rect, _) =
                    ui.allocate_exact_size(egui::vec2(22.0_f32, 20.0_f32), egui::Sense::hover());
                if let Some(pid) = row.persona_id.as_deref() {
                    let sig_rect =
                        Rect::from_center_size(gutter_rect.center(), egui::Vec2::splat(18.0_f32));
                    view.paint_sigil(ui, sig_rect, pid);
                } else if let Some(dot_color) = row.dot {
                    ui.painter().circle_filled(
                        gutter_rect.center(),
                        3.5_f32,
                        p.ink_on(dot_color, base_bg),
                    );
                } else if row.category == Category::Need {
                    let tone = row
                        .status
                        .as_ref()
                        .map_or(p.amber, |(_, st)| st.color(p));
                    ui.painter().circle_filled(
                        gutter_rect.center(),
                        3.5_f32,
                        p.ink_on(tone, base_bg),
                    );
                } else if row.category == Category::Work {
                    // Filled semantic brief/folder glyph (never a hollow unchecked box).
                    let c = gutter_rect.center();
                    let accent_ink = p.ink_on(p.accent, base_bg);
                    let fill = base_bg.lerp_to_gamma(
                        p.accent,
                        if dark { 0.34_f32 } else { 0.22_f32 },
                    );
                    let tab = Rect::from_min_size(
                        Pos2::new(c.x - 5.5_f32, c.y - 4.8_f32),
                        egui::vec2(4.8_f32, 2.2_f32),
                    );
                    let body = Rect::from_min_size(
                        Pos2::new(c.x - 5.5_f32, c.y - 2.8_f32),
                        egui::vec2(11.0_f32, 7.6_f32),
                    );
                    let painter = ui.painter();
                    painter.rect_filled(
                        tab,
                        CornerRadius {
                            nw: 2,
                            ne: 2,
                            sw: 0,
                            se: 0,
                        },
                        accent_ink.gamma_multiply(0.85_f32),
                    );
                    painter.rect(
                        body,
                        CornerRadius::same(2),
                        fill,
                        Stroke::new(0.95_f32, accent_ink),
                        StrokeKind::Inside,
                    );
                    painter.line_segment(
                        [
                            Pos2::new(body.left() + 2.4_f32, body.center().y),
                            Pos2::new(body.right() - 2.4_f32, body.center().y),
                        ],
                        Stroke::new(1.0_f32, accent_ink.gamma_multiply(0.85_f32)),
                    );
                } else {
                    ui.painter().text(
                        gutter_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "›",
                        FontId::monospace(12.5_f32),
                        p.muted,
                    );
                }

                // Shape status pill ONCE (reused directly when painting below).
                let status_pill = row.status.as_ref().map(|(status_label, tone)| {
                    let status_tone = tone.color(p);
                    let st_fill = base_bg.lerp_to_gamma(
                        status_tone,
                        if dark { 0.18_f32 } else { 0.12_f32 },
                    );
                    let st_ink = p.ink_on(status_tone, st_fill);
                    let st_g = egui::WidgetText::from(
                        design::semibold(status_label, 10.0_f32).color(st_ink),
                    )
                    .into_galley(
                        ui,
                        Some(egui::TextWrapMode::Extend),
                        f32::INFINITY,
                        egui::TextStyle::Small,
                    );
                    let ssz = st_g.size();
                    let pw = (ssz.x + 10.0_f32).ceil();
                    let ph = (ssz.y + 4.0_f32).clamp(16.0_f32, row_h - 6.0_f32);
                    (st_g, st_fill, st_ink, pw, ph)
                });
                let status_reserve = status_pill
                    .as_ref()
                    .map_or(0.0_f32, |(_, _, _, pw, _)| *pw + 7.0_f32);

                // Shape bound command shortcut keycap ONCE (reused directly when painting below).
                let shortcut_cap = row.shortcut.map(|sc| {
                    let sc_fill = if selected {
                        p.selection.lerp_to_gamma(p.plinth, 0.55_f32)
                    } else {
                        p.plinth
                    };
                    let sc_ink = p.ink_on(p.muted, sc_fill);
                    let sc_g = egui::WidgetText::from(
                        RichText::new(sc).monospace().size(10.0_f32).color(sc_ink),
                    )
                    .into_galley(
                        ui,
                        Some(egui::TextWrapMode::Extend),
                        f32::INFINITY,
                        egui::TextStyle::Monospace,
                    );
                    let kw = (sc_g.size().x + 10.0_f32).ceil();
                    let kh = (sc_g.size().y + 4.0_f32).clamp(16.0_f32, row_h - 8.0_f32);
                    (sc_g, sc_fill, sc_ink, kw, kh)
                });
                let shortcut_reserve = shortcut_cap
                    .as_ref()
                    .map_or(0.0_f32, |(_, _, _, kw, _)| *kw + 14.0_f32);

                // Unified warm-amber match highlight (identical across Ctrl+K and Ctrl+F titles & subtitles)
                let match_bg = if dark {
                    Color32::from_rgba_unmultiplied(243, 187, 136, 22)
                } else {
                    Color32::from_rgba_unmultiplied(238, 178, 88, 64)
                };
                let match_fg = if dark {
                    Color32::from_rgb(243, 187, 136)
                } else {
                    p.ink_on(p.amber, base_bg)
                };
                let enter_cue_reserve = if selected && shortcut_cap.is_none() {
                    24.0_f32
                } else {
                    0.0_f32
                };

                // Shape primary title ONCE with single-pass truncation and warm-amber match highlight.
                let remaining =
                    (ui.available_width() - shortcut_reserve - enter_cue_reserve).max(80.0_f32);
                let detail_reserve = if row.detail.is_empty() {
                    0.0_f32
                } else {
                    (remaining * 0.34_f32).clamp(72.0_f32, 220.0_f32)
                };
                let title_max_w =
                    (remaining - status_reserve - detail_reserve - 6.0_f32).max(108.0_f32);
                let title_base_font = if selected && query_tokens.is_empty() {
                    FontId::new(13.0_f32, theme::font_semibold())
                } else {
                    FontId::new(13.0_f32, theme::font_medium())
                };
                let title_match_font = FontId::new(13.0_f32, theme::font_semibold());
                let title_galley = layout_highlighted_single_line(
                    ui,
                    &row.title,
                    query_tokens,
                    title_max_w,
                    title_base_font,
                    title_match_font,
                    p.text,
                    match_fg,
                    match_bg,
                );
                let title_sz = title_galley.size();
                let title_w = (title_sz.x + 2.0_f32).ceil().min(title_max_w);
                let (title_rect, _) =
                    ui.allocate_exact_size(egui::vec2(title_w, 18.0_f32), egui::Sense::hover());
                ui.painter().galley(
                    Pos2::new(
                        title_rect.left(),
                        title_rect.center().y - title_sz.y * 0.5_f32,
                    ),
                    title_galley,
                    p.text,
                );

                // Paint pre-shaped Title-Case status micro-pill (WCAG AA).
                if let Some((st_g, st_fill, st_ink, pw, ph)) = status_pill {
                    let ssz = st_g.size();
                    let (pr, _) = ui.allocate_exact_size(egui::vec2(pw, ph), egui::Sense::hover());
                    let painter = ui.painter();
                    painter.rect(
                        pr,
                        CornerRadius::same(4),
                        st_fill,
                        Stroke::new(0.65_f32, st_ink.gamma_multiply(0.38_f32)),
                        StrokeKind::Inside,
                    );
                    painter.galley(
                        Pos2::new(
                            pr.center().x - ssz.x * 0.5_f32,
                            pr.center().y - ssz.y * 0.5_f32,
                        ),
                        st_g,
                        st_ink,
                    );
                }

                // Shape secondary detail ONCE with single-pass truncation and warm-amber match highlight.
                let detail_avail =
                    (ui.available_width() - shortcut_reserve - enter_cue_reserve - 4.0_f32)
                        .max(0.0_f32);
                if !row.detail.is_empty() && detail_avail >= 24.0_f32 {
                    let detail_ink = if selected {
                        p.ink_on(p.muted, p.selection)
                    } else {
                        p.muted
                    };
                    let detail_galley = layout_highlighted_single_line(
                        ui,
                        &row.detail,
                        query_tokens,
                        detail_avail,
                        FontId::proportional(11.5_f32),
                        FontId::new(11.5_f32, theme::font_semibold()),
                        detail_ink,
                        match_fg,
                        match_bg,
                    );
                    let dsz = detail_galley.size();
                    let dw = dsz.x.ceil().min(detail_avail);
                    let (dr, _) =
                        ui.allocate_exact_size(egui::vec2(dw, 18.0_f32), egui::Sense::hover());
                    ui.painter().galley(
                        Pos2::new(dr.left(), dr.center().y - dsz.y * 0.5_f32),
                        detail_galley,
                        detail_ink,
                    );
                }

                // Right-aligned bound shortcut keycap or quiet `↵` active-row cue.
                if let Some((sc_g, sc_fill, sc_ink, kw, kh)) = shortcut_cap {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_space(6.0_f32);
                        let (kr, _) =
                            ui.allocate_exact_size(egui::vec2(kw, kh), egui::Sense::hover());
                        let ksz = sc_g.size();
                        let painter = ui.painter();
                        painter.rect(
                            kr,
                            CornerRadius::same(4),
                            sc_fill,
                            Stroke::new(0.75_f32, p.border),
                            StrokeKind::Inside,
                        );
                        painter.galley(
                            Pos2::new(
                                kr.center().x - ksz.x * 0.5_f32,
                                kr.center().y - ksz.y * 0.5_f32,
                            ),
                            sc_g,
                            sc_ink,
                        );
                    });
                } else if selected {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_space(6.0_f32);
                        ui.label(
                            RichText::new("↵")
                                .monospace()
                                .size(11.0_f32)
                                .color(p.ink_on(p.accent, base_bg).gamma_multiply(0.82_f32)),
                        );
                    });
                }
            },
        )
        .response
        .interact(egui::Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);

    // Unified selection wash + inset 2.5px warm-copper pill bar (never slicing rounded corner)
    let bg_rect = resp.rect.shrink2(egui::vec2(0.0_f32, 1.0_f32));
    if selected {
        let sel_fill = p
            .panel
            .lerp_to_gamma(p.accent, if dark { 0.14_f32 } else { 0.10_f32 });
        let bar = Rect::from_min_max(
            Pos2::new(bg_rect.left() + 3.0_f32, bg_rect.top() + 5.0_f32),
            Pos2::new(bg_rect.left() + 5.5_f32, bg_rect.bottom() - 5.0_f32),
        );
        ui.painter().set(
            bg_slot,
            Shape::Vec(vec![
                egui::epaint::RectShape::filled(bg_rect, CornerRadius::same(6), sel_fill).into(),
                egui::epaint::RectShape::stroke(
                    bg_rect,
                    CornerRadius::same(6),
                    Stroke::new(0.9_f32, p.accent.gamma_multiply(0.55_f32)),
                    StrokeKind::Inside,
                )
                .into(),
                egui::epaint::RectShape::filled(
                    bar,
                    CornerRadius::same(2),
                    p.ink_on(p.accent, sel_fill),
                )
                .into(),
            ]),
        );
    } else if resp.hovered() {
        ui.painter().set(
            bg_slot,
            egui::epaint::RectShape::filled(bg_rect, CornerRadius::same(6), p.hover),
        );
    }

    resp
}
