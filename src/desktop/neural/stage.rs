//! Persona Studio's single screen. There are no pages: a calm single top bar,
//! the central Stage (personas → doing now → work → outcomes → deliveries), a
//! Focus drawer on the right, an inline Needs-you strip and the unified
//! timeline at the bottom. Every region reads the same `StageModel` and
//! selection only ever changes `Focus`; deep tools open in a floating sheet
//! over the Stage, never instead of it.
use super::*;
pub(super) mod model;
mod canvas;
mod drawer;
mod needs;
pub(super) mod palette;
mod stream;
mod timeline;
pub(super) use model::{Builder, Node, StageModel};

const TOOL_SCRIM_ID: &str = "stage-tool-scrim";
const TOOL_SHEET_ID: &str = "stage-tool-sheet";
const DELIVERY_READER_SCRIM_ID: &str = "stage-delivery-reader-scrim";
const DELIVERY_READER_SHEET_ID: &str = "stage-delivery-reader-sheet";
const WORKSPACE_SLUG_MAX_W: f32 = 248.0_f32;

/// Humanize raw hyphenated/underscored workspace slugs (`"workshop-tea"` → `"Workshop Tea"`)
/// while leaving already-formatted human names untouched.
fn humanize_workspace_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(' ') || (!trimmed.contains('-') && !trimmed.contains('_')) {
        return trimmed.to_owned();
    }
    let words: Vec<String> = trimmed
        .split(['-', '_'])
        .filter(|seg| !seg.is_empty())
        .map(|seg| {
            let lower = seg.to_ascii_lowercase();
            match lower.as_str() {
                "ai" | "api" | "llm" | "pcb" | "eda" | "pdf" | "sql" | "wal" | "cli" | "ui"
                | "ux" | "cu" | "gpu" | "cpu" => lower.to_ascii_uppercase(),
                _ => {
                    let mut chars = seg.chars();
                    match chars.next() {
                        None => String::new(),
                        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                    }
                }
            }
        })
        .collect();
    if words.is_empty() {
        trimmed.to_owned()
    } else {
        words.join(" ")
    }
}

/// What the operator is looking at. Persisted in `desktop-layout.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Focus {
    #[default]
    None,
    Persona(String),
    Work(String),
    /// Outcome reference, `outcome:<id>@<revision>`.
    Outcome(String),
    /// Exact delivery edition, `delivery:<id>@<revision>`.
    Delivery(String),
    /// Timeline event sequence.
    Event(i64),
    /// Human request edition, `human_request:<id>@<revision>`.
    Request(String),
}

impl Focus {
    /// Whether the entity this focus references still exists in `model`.
    pub(crate) fn exists(&self, model: &StageModel) -> bool {
        match self {
            Self::None => true,
            Self::Persona(id) => model.persona(id).is_some(),
            Self::Work(id) => model.work(id).is_some(),
            Self::Outcome(r) => model.outcome(r).is_some(),
            Self::Delivery(r) => model.delivery(r).is_some(),
            Self::Event(seq) => model.entry(*seq).is_some(),
            Self::Request(r) => model
                .need(r)
                .is_some_and(|n| n.kind == model::NeedKind::Request),
        }
    }
    /// The Stage node this focus highlights.
    pub(crate) fn node(&self, model: &StageModel) -> Option<Node> {
        match self {
            Self::None => None,
            Self::Persona(id) => Some(Node::Persona(id.clone())),
            Self::Work(id) => Some(Node::Work(id.clone())),
            Self::Outcome(r) => Some(Node::Outcome(r.clone())),
            Self::Delivery(r) => Some(Node::Delivery(r.clone())),
            Self::Event(seq) => model.entry(*seq).map(|e| {
                if model.persona(&e.actor).is_some() {
                    Node::Persona(e.actor.clone())
                } else {
                    Node::Work(e.work.clone())
                }
            }),
            Self::Request(r) => model.need(r).and_then(|n| n.work.clone()).map(Node::Work),
        }
    }
    /// The work this focus belongs to, if any.
    pub(crate) fn work<'a>(&'a self, model: &'a StageModel) -> Option<&'a str> {
        match self {
            Self::None => None,
            Self::Persona(id) => model.persona(id).and_then(|p| p.work.as_deref()),
            Self::Work(id) => Some(id),
            Self::Outcome(r) => model.outcome(r).map(|o| o.work.as_str()),
            Self::Delivery(r) => model.delivery(r).map(|d| d.work.as_str()),
            Self::Event(seq) => model.entry(*seq).map(|e| e.work.as_str()),
            Self::Request(r) => model.need(r).and_then(|n| n.work.as_deref()),
        }
    }
}

/// Deep tools. They open in one floating sheet over the Stage for the current
/// focus; closing it returns to exactly the same Stage and Focus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tool {
    /// Live board of one work: stream, brief & files, journal, status, composer.
    Activity,
    /// Delivery desk for the focused edition: preview, checks, accept/return.
    Delivery,
    /// Persona profile: packages, briefs, images, files, connections.
    Profile,
    /// Human request detail and response.
    Inbox,
    Responsibilities,
    Agreements,
    Artifacts,
    Character,
    Atlas,
    Usage,
}

impl Tool {
    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Activity => "Activity board",
            Self::Delivery => "Delivery desk",
            Self::Profile => "Persona profile",
            Self::Inbox => "Request",
            Self::Responsibilities => "Responsibilities",
            Self::Agreements => "Agreement book",
            Self::Artifacts => "Files",
            Self::Character => "Character Lab",
            Self::Atlas => "Character Atlas",
            Self::Usage => "LLM API Tracker",
        }
    }
}

/// Intents the regions emit; `App` executes them after painting.
#[derive(Clone, Debug)]
pub(crate) enum Action {
    /// Open a deep tool for the current focus.
    OpenTool(Tool),
    /// Close any open floating tool sheet and return to the Stage.
    CloseTool,
    /// Open an asset/record reference in the file sheet.
    OpenResource(String),
    /// Open a delivery in the 1-Click Delivery Reader overlay (optionally targeting an artifact).
    OpenDeliveryReader { reference: String, artifact: Option<String> },
    /// Background-prefetch a delivery's primary artifact for instant 1-click reading.
    PrefetchDelivery(String),
    /// Start following the workspace.
    Run,
    /// Ask the active run to finish.
    FinishRun,
    /// Pause global scheduling.
    Pause,
    /// Drain: pause admission of new calls (`scope: "admission", state: "paused"`).
    Drain,
    /// Cancel global scheduling and abort in-flight work (`scope: "global", state: "canceled"`).
    CancelGlobal,
    /// Pause scheduling for one work (`work:<id>`).
    PauseWork(String),
    /// Cancel scheduling for one work (`work:<id>`, `state: "canceled"`).
    CancelWork(String),
    /// Pause scheduling for one persona (`persona:<id>`).
    PausePersona(String),
    /// Cancel scheduling for one persona (`persona:<id>`, `state: "canceled"`).
    CancelPersona(String),
    /// Re-enable a paused/canceled control scope (`global`, `persona:<id>`, …).
    Enable(String),
    /// Review waiting/stopped personas and request fresh decisions.
    ResumeAll,
    /// Review waiting/stopped personas in a specific work and request fresh decisions.
    ResumeAllIn(String),
    /// Open single-persona resume dialog for the current selection.
    ResumePersona,
    /// Open single-persona resume dialog for a specific work and persona.
    ResumePersonaIn { work: String, persona: String },
    NewBrief,
    /// Amend the active work's current brief.
    AmendBrief,
    NewConversation,
    NewPersona,
    /// Open the participation invitation dialog for a work and/or persona.
    InviteToWork { work: Option<String>, persona: Option<String> },
    /// Address a persona in a work's live composer sheet.
    Message { work: String, persona: String },
    /// Send a direct message to a persona inline from the Stage drawer.
    SendMessage { work: String, persona: String, text: String },
    /// Accept or return a delivery inline from the Stage drawer.
    ReviewDelivery { delivery: String, brief: String, reject: bool, reason: String },
    /// Respond to a human request inline from the Stage drawer with an explicit Human Action Boundary disposition.
    RespondRequest {
        request: String,
        response: ai_personas::neural::human_requests::Response,
        note: String,
    },
    /// Scope the Stage view to one work (`Some(work_id)`) or all works (`None`).
    SetScope(Option<String>),
    /// Filter Stage deliveries to those awaiting review.
    FilterDeliveriesReview,
    /// Full-text workspace search (⌘F).
    Find,
    Settings,
    Library,
    FileViewer,
    CommandBench,
    OpenRelationships,
    OperatorDesk,
    ToggleTheme,
    ToggleDrawer,
    Palette,
    ToggleMindStream,
    OpenMindStream,
    OpenDockMode(stream::DockMode),
    ToggleDeltaStage,
    InspectFlowRelay { relay_id: u64, expand: bool },
    ToggleFlowStage,
    OpenCommandReceipt(String),
    /// Open the rejected response record inspector for a `decision_rejected` event sequence.
    OpenRejection(i64),
    RequestFlowDetail(crate::desktop::flow::FlowDetailKey),
    LoadOlderFlow,
}

#[derive(Default)]
pub(crate) struct Actions(Vec<Action>);

impl Actions {
    pub(crate) fn push(&mut self, action: Action) {
        self.0.push(action);
    }
}

/// Read-only context every region paints from.
pub(crate) struct View<'a> {
    pub model: &'a StageModel,
    pub flow: &'a crate::desktop::flow::FlowLedger,
    pub flow_details: &'a crate::desktop::flow::FlowDetailCache,
    pub busy: bool,
    pub dialog_open: bool,
    pub overlay_open: bool,
    pub scope_work: Option<&'a str>,
    pub root: &'a std::path::Path,
}

impl View<'_> {
    pub(crate) fn paint_sigil(&self, ui: &Ui, rect: egui::Rect, id: &str) {
        if !ui.is_rect_visible(rect) {
            return;
        }
        let (spec, color) = self
            .model
            .persona(id)
            .map(|p| (p.sigil, p.color))
            .unwrap_or_else(|| (design::PersonaSigilSpec::seeded(id), persona_color(id)));
        design::persona_sigil(ui, rect, self.model.label(id), color, &spec);
    }
    pub(crate) fn color(&self, id: &str) -> Color32 {
        self.model
            .persona(id)
            .map(|p| p.color)
            .unwrap_or_else(|| persona_color(id))
    }
    /// Highlight set for the current focus (empty = nothing dimmed).
    pub(crate) fn lit(&self, focus: &Focus) -> BTreeSet<Node> {
        focus.node(self.model).map(|n| self.model.neighbors(&n)).unwrap_or_default()
    }
}

#[derive(Default)]
pub(crate) struct Stage {
    pub model: Arc<StageModel>,
    usage_sigils: BTreeMap<String, design::PersonaSigilSpec>,
    usage_sigils_generation: u64,
    usage_sigils_work: Option<String>,
    pub scope_work: Option<String>,
    pub(super) sheet_maximized: bool,
    pub(super) drawer_collapsed: bool,
    sheet_restore_rect: Option<egui::Rect>,
    sheet_restore_pending: bool,
    pub(super) artifacts_sidebar_open: bool,
    pub(super) artifacts_sidebar_init: bool,
    last_sheet_tool: Option<Tool>,
    /// Non-modal sublayers attached directly to the active tool sheet (e.g., `MarkdownDocView` /
    /// `OfficeView` outline pill & TOC card). `egui-0.33.3` clears `areas.sublayers` inside
    /// `end_pass()` while keeping those IDs in `visible_areas_last_frame`, so capturing
    /// `areas.child_layers(sheet_layer)` right after `win.show` prevents false-positive
    /// `higher_modal_open` deadlocks on the next frame.
    sheet_owned_sublayers: std::collections::HashSet<egui::LayerId>,
    reader_owned_sublayers: std::collections::HashSet<egui::LayerId>,
    colab_receipt_cache: Option<StageColabReceiptCache>,
    pub canvas: canvas::State,
    pub(crate) delta_view: canvas::StageDeltaView,
    dock_size_before_delta_expand: Option<stream::DockSize>,
    last_delta_expanded: bool,
    pub drawer: drawer::State,
    pub palette: palette::State,
    pub timeline: timeline::State,
    pub stream: stream::StreamMonitorState,
    live_route_checked: Option<std::time::Instant>,
    live_colab_state: Option<ai_personas::colab_cli::runtime::ManagedColabState>,
    booting_colab_checked: Option<std::time::Instant>,
    booting_colab_state: Option<ai_personas::colab_cli::runtime::ManagedColabState>,
    live_local_state: Option<ai_personas::local_llm::ManagedServerState>,
    colab_boot_phase_key: Option<(String, String)>,
    colab_boot_phase_started: Option<std::time::Instant>,
    last_notice_text: Option<String>,
    notice_shown_at: Option<std::time::Instant>,
    top_chrome_bottom: f32,
    retry_request_ids: BTreeMap<String, String>,
    pending_request_fingerprint: Option<String>,
    pending_msg_draft: Option<(String, String, String)>,
    pending_request_reply: Option<(String, String)>,
}

impl Stage {
    pub(super) fn stable_request_id(
        &mut self,
        prefix: &str,
        fingerprint: &str,
    ) -> ai_personas::neural::Result<String> {
        if let Some(existing) = self.retry_request_ids.get(fingerprint) {
            return Ok(existing.clone());
        }
        if self.retry_request_ids.len() >= 32 {
            self.retry_request_ids.clear();
        }
        let id = ai_personas::neural::id(prefix)?;
        self.retry_request_ids
            .insert(fingerprint.to_owned(), id.clone());
        Ok(id)
    }

    pub(super) fn finish_stage_request(&mut self, succeeded: bool) {
        let pending_fp = self.pending_request_fingerprint.take();
        let pending_msg = self.pending_msg_draft.take();
        let pending_reply = self.pending_request_reply.take();
        if succeeded {
            if let Some(fp) = pending_fp {
                self.retry_request_ids.remove(&fp);
            }
            if let Some((persona, work, text)) = pending_msg {
                self.drawer
                    .clear_msg_draft_if_matches(&persona, &work, &text);
            }
        } else if let Some((request, note)) = pending_reply {
            self.drawer.restore_request_reply_if_empty(&request, &note);
        }
    }
    /// Track elapsed seconds in the current Colab bootstrap phase so stages whose
    /// status message does not embed a timer still show live progress every second.
    fn track_colab_boot_phase_elapsed(
        &mut self,
        in_flight: Option<&(
            ai_personas::colab_cli::ColabAccelerator,
            bool,
            Option<ai_personas::colab_cli::ColabProgress>,
        )>,
        starting_colab: bool,
    ) -> Option<u64> {
        let key = if let Some((accel_kind, high_mem, progress)) = in_flight {
            let stage = progress
                .as_ref()
                .map(|p| p.stage.trim().to_ascii_lowercase())
                .unwrap_or_default();
            let active_accel = progress
                .as_ref()
                .and_then(|p| detect_colab_progress_accel(&p.message))
                .unwrap_or_else(|| compact_colab_accel_label(*accel_kind, *high_mem));
            Some((stage, active_accel.to_owned()))
        } else if starting_colab {
            Some(("starting".to_owned(), String::new()))
        } else {
            None
        };
        let Some(key) = key else {
            self.colab_boot_phase_key = None;
            self.colab_boot_phase_started = None;
            return None;
        };
        if self.colab_boot_phase_key.as_ref() != Some(&key) {
            self.colab_boot_phase_key = Some(key);
            self.colab_boot_phase_started = Some(std::time::Instant::now());
        }
        self.colab_boot_phase_started
            .map(|started| started.elapsed().as_secs())
    }

    fn clear_inactive_colab_route_state(&mut self) {
        self.booting_colab_state = None;
        self.booting_colab_checked = None;
        self.live_colab_state = None;
        self.live_route_checked = None;
    }

    /// Refresh the local managed-runtime liveness cache at most once every 2 seconds.
    /// Reads only local state JSON + `/proc/<pid>` (<0.2ms, zero network I/O, zero idle repaint).
    fn refresh_live_route_cache(&mut self) {
        if self
            .live_route_checked
            .is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(2))
        {
            self.live_colab_state = ai_personas::colab_cli::runtime::load_live_colab_state();
            self.live_local_state = ai_personas::local_llm::load_live_server_state();
            self.live_route_checked = Some(std::time::Instant::now());
        }
    }

    /// Refresh bootstrapping Colab metadata (including `bootstrap_stage` and resolved `model_id`)
    /// at most twice per second while a Colab start is in flight.
    fn refresh_booting_colab_cache(&mut self) {
        if self
            .booting_colab_checked
            .is_none_or(|t| t.elapsed() >= std::time::Duration::from_millis(500))
        {
            self.booting_colab_state = ai_personas::colab_cli::runtime::load_colab_state()
                .filter(|ms| ms.status.eq_ignore_ascii_case("bootstrapping"));
            self.booting_colab_checked = Some(std::time::Instant::now());
        }
    }

    /// Auto-compact the bottom dock to `Ticker` (34px) when the in-place Visual Delta
    /// Stage expands (`false -> true`), and restore the prior dock size when collapsing
    /// (`true -> false`) unless the operator manually expanded the dock in the meantime.
    fn sync_dock_for_delta_expand(
        &mut self,
        ctx: &egui::Context,
        dock_size_override_on_expand: Option<stream::DockSize>,
    ) {
        let expanded = self.delta_view.expanded;
        if expanded && !self.last_delta_expanded {
            let prev = dock_size_override_on_expand.unwrap_or(self.stream.size);
            if prev != stream::DockSize::Ticker {
                self.dock_size_before_delta_expand = Some(prev);
            }
            if self.stream.size != stream::DockSize::Ticker {
                self.stream.set_size(stream::DockSize::Ticker);
                ctx.request_repaint();
            }
        } else if !expanded && self.last_delta_expanded {
            if let Some(prev) = self.dock_size_before_delta_expand.take() {
                if self.stream.size == stream::DockSize::Ticker {
                    self.stream.set_size(prev);
                    ctx.request_repaint();
                }
            }
        } else if expanded && self.stream.size != stream::DockSize::Ticker {
            // Operator manually expanded the dock while the Visual Delta Stage was open;
            // keep their manual dock posture when collapsing later.
            self.dock_size_before_delta_expand = None;
        }
        self.last_delta_expanded = expanded;
    }
}

impl App {
    /// The whole window, every frame.
    pub(super) fn stage_shell(&mut self, ctx: &egui::Context) {
        let prev_wants_kb = ctx.data(|d| {
            d.get_temp::<bool>(egui::Id::new("studio_prev_wants_kb"))
                .unwrap_or(false)
        });
        ctx.data_mut(|d| d.insert_temp(egui::Id::new("studio_tool_sheet_occluded"), false));
        self.llm_tracker.bind_repaint_ctx(ctx);
        let focused_work = self
            .stage
            .scope_work
            .clone()
            .or_else(|| self.focus.work(&self.stage.model).map(ToOwned::to_owned))
            .or_else(|| (!self.work.is_empty()).then(|| self.work.clone()));
        self.llm_tracker
            .set_context(Some(&self.root), focused_work.as_deref());
        let tracker_live = self.stage.model.pulse.live > 0 || self.running;
        let _ = self
            .llm_tracker
            .poll(tracker_live, self.tool == Some(Tool::Usage));
        let mut actions = Actions::default();
        let palette_blocked = self.dialog.is_some()
            || self.workspace_find.open
            || self.file_history.is_open()
            || self.command_bench.open
            || self.print_preview.is_some()
            || self.export_dialog.is_some()
            || self.intake.is_some()
            || self.finding_notice.is_some()
            || self.role_receipts.is_some()
            || self.rejection.is_some()
            || self.requested_activities.is_open()
            || egui::Popup::is_any_open(ctx)
            || ctx.memory(|m| {
                m.top_modal_layer().is_some_and(|layer| {
                    !self.stage.palette.open || layer.id != egui::Id::new("stage-palette-area")
                })
            });
        if !self.snapshot.status.is_null()
            && !palette_blocked
            && ctx.input_mut(|i| i.consume_shortcut(&palette::SHORTCUT))
        {
            actions.push(Action::Palette);
        }
        self.stage.sync_dock_for_delta_expand(ctx, None);
        if self.tool.is_none() {
            self.responsibilities.clear_return();
            if self.rejection.is_some() {
                egui::Area::new(egui::Id::new("stage-return-cleanup"))
                    .order(egui::Order::Background)
                    .fixed_pos(egui::Pos2::ZERO)
                    .interactable(false)
                    .show(ctx, |ui| {
                        self.rejection_return(ui);
                    });
            }
        }
        if !self.snapshot.status.is_null() {
            if self
                .stage
                .scope_work
                .as_deref()
                .is_some_and(|w| self.stage.model.work(w).is_none())
            {
                self.stage.scope_work = None;
            }
            let awaiting_event_backfill = matches!(
                self.focus,
                Focus::Event(seq)
                    if !self.stage.model.hydration.events_complete
                        && seq < self.stage.model.hydration.oldest_loaded_seq
            );
            if !awaiting_event_backfill && !self.focus.exists(&self.stage.model) {
                // When an operator takes or adds an observation to a human request,
                // the runtime writes a new `@rev` handle (`human_request:<id>@2`).
                // Follow the open revision sharing the same base request ID instead
                // of kicking the user back to `Focus::None`.
                let advanced_request = match &self.focus {
                    Focus::Request(r) => {
                        let base_id = r.rsplit_once('@').map_or(r.as_str(), |(id, _)| id);
                        self.stage
                            .model
                            .needs
                            .iter()
                            .find(|n| {
                                n.kind == model::NeedKind::Request
                                    && n.reference
                                        .rsplit_once('@')
                                        .map_or(n.reference.as_str(), |(id, _)| id)
                                        == base_id
                            })
                            .map(|n| n.reference.clone())
                    }
                    _ => None,
                };
                self.focus = match advanced_request {
                    Some(next_ref) => Focus::Request(next_ref),
                    None => Focus::None,
                };
            }
            let ui_now = ctx.input(|i| i.time);
            self.stage.stream.record_sample(&self.stage.model, ui_now);
        }
        self.stage_top_bar(ctx, &mut actions);
        if self.snapshot.status.is_null() {
            if self.stage.usage_sigils_work.is_some() {
                self.stage.usage_sigils.clear();
                self.stage.usage_sigils_work = None;
            }
            self.stage_loading_panel(ctx, &mut actions);
            self.apply_stage_actions(ctx, actions);
            let wants_kb = ctx.wants_keyboard_input();
            ctx.data_mut(|d| {
                d.insert_temp(egui::Id::new("studio_prev_wants_kb"), wants_kb);
            });
            return;
        }
        let model = self.stage.model.clone();
        let scope_work = self.stage.scope_work.clone();
        let dialog_open = self.dialog.is_some();
        let overlay_open = dialog_open
            || self.tool.is_some()
            || self.delivery_reader.is_open()
            || self.stage.palette.open
            || self.workspace_find.open
            || self.file_history.is_open()
            || self.command_bench.open
            || self.print_preview.is_some()
            || self.export_dialog.is_some()
            || self.intake.is_some()
            || self.finding_notice.is_some()
            || self.role_receipts.is_some()
            || self.rejection.is_some()
            || self.requested_activities.is_open()
            || ctx.memory(|m| m.top_modal_layer().is_some());
        let view = View {
            model: &model,
            flow: &self.flow_ledger,
            flow_details: &self.flow_details,
            busy: self.busy,
            dialog_open,
            overlay_open,
            scope_work: scope_work.as_deref(),
            root: &self.root,
        };
        let before = self.focus.clone();
        let mut focus = self.focus.clone();
        let p = theme::Palette::new(self.layout.dark);
        let viewport_w = ctx.content_rect().width().max(320.0_f32);
        let delta_rev_before_drawer = self.stage.delta_view.selected_rev_id;
        if self.stage.drawer_collapsed {
            let rail = egui::SidePanel::right("stage-drawer-rail")
                .resizable(false)
                .exact_width(28.0_f32)
                .show_separator_line(false)
                .frame(
                    egui::Frame::new()
                        .fill(p.panel)
                        .inner_margin(egui::Margin::symmetric(3, 10)),
                )
                .show(ctx, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.spacing_mut().item_spacing.y = 8.0_f32;
                        let expand_btn = egui::Button::new(
                            design::semibold("‹", 15.0_f32).color(p.muted),
                        )
                        .fill(p.field)
                        .stroke(Stroke::new(0.8_f32, p.border))
                        .corner_radius(6)
                        .min_size(egui::vec2(22.0_f32, 24.0_f32));
                        if ui
                            .add(expand_btn)
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text("Expand focus drawer")
                            .clicked()
                        {
                            actions.push(Action::ToggleDrawer);
                        }
                        if focus != Focus::None {
                            let (pip, _) = ui.allocate_exact_size(
                                egui::vec2(8.0_f32, 8.0_f32),
                                egui::Sense::hover(),
                            );
                            ui.painter().circle_filled(pip.center(), 3.2_f32, p.ink(p.accent));
                        }
                    });
                });
            let rr = rail.response.rect;
            ctx.layer_painter(rail.response.layer_id).line_segment(
                [
                    egui::pos2(rr.left() + 0.5_f32, rr.top()),
                    egui::pos2(rr.left() + 0.5_f32, rr.bottom()),
                ],
                Stroke::new(1.0_f32, p.border),
            );
        } else {
            let drawer_max = if viewport_w < 1180.0_f32 {
                (viewport_w * 0.28_f32).clamp(244.0_f32, 286.0_f32)
            } else {
                (viewport_w * 0.42_f32).clamp(300.0_f32, 560.0_f32)
            };
            let drawer_min = if viewport_w < 1180.0_f32 {
                236.0_f32.min(drawer_max)
            } else {
                280.0_f32.min(drawer_max)
            };
            let drawer_default =
                (viewport_w * 0.25_f32).clamp(drawer_min, drawer_max.min(380.0_f32));
            let drawer_pad_x = if viewport_w < 1180.0_f32 { 11 } else { 16 };
            let drawer_panel = egui::SidePanel::right("stage-drawer")
                .resizable(true)
                .show_separator_line(false)
                .default_width(drawer_default)
                .width_range(drawer_min..=drawer_max)
                .frame(
                    egui::Frame::new()
                        .fill(p.panel)
                        .inner_margin(egui::Margin::symmetric(drawer_pad_x, 12)),
                )
                .show(ctx, |ui| {
                    drawer::show(
                        ui,
                        &view,
                        &mut self.stage.drawer,
                        &self.stage.stream,
                        &self.delta_ledger,
                        &mut self.delta_service,
                        &mut self.stage.delta_view,
                        &mut focus,
                        &mut actions,
                    )
                });
            let dr = drawer_panel.response.rect;
            ctx.layer_painter(drawer_panel.response.layer_id).line_segment(
                [
                    egui::pos2(dr.left() + 0.5_f32, dr.top()),
                    egui::pos2(dr.left() + 0.5_f32, dr.bottom()),
                ],
                Stroke::new(1.0_f32, p.border),
            );
        }
        self.stage.sync_dock_for_delta_expand(ctx, None);
        if self.stage.delta_view.expanded
            && self.stage.delta_view.selected_rev_id != delta_rev_before_drawer
            && self.stage.stream.size == stream::DockSize::Expanded
        {
            self.stage.stream.set_size(stream::DockSize::Docked);
        }

        let dock_size_before = self.stage.stream.size;
        let mut dock_size_override: Option<stream::DockSize> = None;
        if self.stage.stream.size == stream::DockSize::Expanded {
            needs::show(ctx, &view, &mut focus, &mut actions);
            let dock_out = stream::show_live_dock(
                ctx,
                true,
                &view,
                &mut self.stage.stream,
                &mut self.stage.timeline,
                &self.delta_ledger,
                &mut self.delta_service,
                self.stage.delta_view.selected_rev_id,
                &mut focus,
                &mut actions,
            );
            apply_dock_output(
                ctx,
                &dock_out,
                &self.delta_ledger,
                &mut self.stage.stream,
                &mut self.stage.delta_view,
            );
            if dock_out.open_delta_on_stage.is_some() {
                dock_size_override = Some(dock_size_before);
            }
        } else {
            let out = stream::show_live_dock(
                ctx,
                false,
                &view,
                &mut self.stage.stream,
                &mut self.stage.timeline,
                &self.delta_ledger,
                &mut self.delta_service,
                self.stage.delta_view.selected_rev_id,
                &mut focus,
                &mut actions,
            );
            apply_dock_output(
                ctx,
                &out,
                &self.delta_ledger,
                &mut self.stage.stream,
                &mut self.stage.delta_view,
            );
            if out.open_delta_on_stage.is_some() {
                dock_size_override = Some(dock_size_before);
            }
            needs::show(ctx, &view, &mut focus, &mut actions);
            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(p.canvas).inner_margin(egui::Margin::symmetric(12, 10)))
                .show(ctx, |ui| {
                    canvas::show(
                        ui,
                        &view,
                        &mut self.stage.canvas,
                        &self.stage.stream,
                        &self.delta_ledger,
                        &mut self.delta_service,
                        &mut self.stage.delta_view,
                        &mut focus,
                        &mut actions,
                    )
                });
        }
        let palette_was_open = self.stage.palette.open;
        let palette_focused =
            palette::show(ctx, &view, &mut self.stage.palette, &mut focus, &mut actions);
        if focus != before {
            if focus != Focus::None && self.stage.drawer_collapsed {
                self.stage.drawer_collapsed = false;
            }
            self.set_focus(focus);
        }
        if palette_focused {
            if self.tool.is_some() {
                self.close_tool_sheet(ctx);
            }
            if self.delivery_reader.is_open() {
                self.delivery_reader.close();
                ctx.request_repaint();
            }
        }
        self.apply_stage_actions(ctx, actions);
        self.stage.sync_dock_for_delta_expand(ctx, dock_size_override);
        if self.stage.stream.size != dock_size_before {
            ctx.request_repaint();
        }
        // Single unified Stage animation + elapsed-clock repaint coordinator
        // (delta playback schedules its own step timer; strict 0.0 Hz when idle/static).
        let ui_now = ctx.input(|i| i.time);
        let runner_live = self.stage.model.pulse.runner || self.runner_observed();
        let any_live = self.stage_any_live();
        let is_animating = if !any_live && !runner_live && design::is_software_gl() {
            false
        } else {
            self.stage.stream.is_animating(&self.stage.model, ui_now)
        };
        if !design::is_software_gl() {
            if is_animating {
                ctx.request_repaint_after(design::calm_animation_interval(67));
            } else if any_live {
                ctx.request_repaint_after(Duration::from_secs(1));
            }
        } else if any_live || is_animating {
            let pixels = design::framebuffer_pixels();
            let tick = if pixels >= 6_000_000 {
                Duration::from_secs(3)
            } else {
                Duration::from_secs(1)
            };
            ctx.request_repaint_after(tick);
        }
        self.tool_sheet(ctx);
        self.delivery_reader_sheet(ctx);
        if self.dialog.is_none()
            && !palette_was_open
            && !self.stage.palette.open
            && self.can_dismiss_tool_sheet(ctx)
            && !ctx.wants_keyboard_input()
        {
            if prev_wants_kb {
                // In egui 0.33.3, Focus::begin_pass clears keyboard focus on Esc before app code
                // runs. Consume Esc without unwinding the tool sheet / dock / Focus / scope so the
                // 1st Esc strictly blurs the focused TextEdit and the 2nd Esc unwinds the layer.
                let _ = ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
            } else if self.tool.is_some() {
                let find_overlay_open = (self.tool == Some(Tool::Artifacts)
                    && (self.viewer.find_is_open() || self.files.find_is_open()))
                    || (self.tool == Some(Tool::Delivery) && self.delivery_desk.find_is_open())
                    || self.file_history.find_is_open();
                if !find_overlay_open
                    && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
                {
                    self.close_tool_sheet(ctx);
                }
            } else if self.delivery_reader.is_open()
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                self.delivery_reader.close();
                ctx.request_repaint();
            } else if self.stage.stream.size == stream::DockSize::Expanded
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                self.stage.stream.set_size(stream::DockSize::Docked);
                ctx.request_repaint();
            } else if self.stage.delta_view.expanded
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                self.stage.delta_view.collapse();
                self.stage.sync_dock_for_delta_expand(ctx, None);
                ctx.request_repaint();
            } else if self.focus != Focus::None
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                self.set_focus(Focus::None);
                ctx.request_repaint();
            } else if self.stage.scope_work.is_some()
                && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
            {
                self.stage.scope_work = None;
                ctx.request_repaint();
            }
        }
        let wants_kb = ctx.wants_keyboard_input();
        ctx.data_mut(|d| {
            d.insert_temp(egui::Id::new("studio_prev_wants_kb"), wants_kb);
        });
    }

    /// Whether any persona or workcell on the Stage is genuinely live right now.
    /// Settles cleanly to `false` (0 Hz idle) once `!runner_live` and no fresh
    /// active stream remains.
    pub(super) fn stage_any_live(&self) -> bool {
        let runner_live = self.stage.model.pulse.runner || self.runner_observed();
        if runner_live {
            return self.stage.model.pulse.live > 0
                || self.stage.model.personas.iter().any(|p| p.state.is_live())
                || !self.stage.model.active_workcells.is_empty();
        }
        let now_unix = ai_personas::neural::now();
        const UNOBSERVED_FRESH_SECS: i64 = 10;
        let has_fresh_persona_stream = self.stage.model.personas.iter().any(|p| {
            p.state.is_live()
                && p.stream_bytes > 0
                && p.stream_observed_at.is_some_and(|ts| {
                    ts > 0 && now_unix.saturating_sub(ts) <= UNOBSERVED_FRESH_SECS
                })
                && p.active_workcell.as_ref().is_none_or(|wc| {
                    wc.execution_transport
                        .as_deref()
                        .map(str::trim)
                        .is_some_and(|t| t.eq_ignore_ascii_case("chrome_extension"))
                })
        });
        let has_fresh_workcell = self.stage.model.active_workcells.iter().any(|wc| {
            wc.execution_transport
                .as_deref()
                .map(str::trim)
                .is_some_and(|t| t.eq_ignore_ascii_case("chrome_extension"))
                && wc.updated > 0
                && now_unix.saturating_sub(wc.updated) <= UNOBSERVED_FRESH_SECS
                && self.stage.model.persona(&wc.actor).is_none_or(|p| {
                    p.stream_bytes > 0
                        && p.stream_observed_at.is_some_and(|ts| {
                            ts > 0 && now_unix.saturating_sub(ts) <= UNOBSERVED_FRESH_SECS
                        })
                })
        });
        has_fresh_persona_stream || has_fresh_workcell
    }

    /// Centered editorial card shown while workspace data is loading or unavailable.
    fn stage_loading_panel(&mut self, ctx: &egui::Context, actions: &mut Actions) {
        let dark = self.layout.dark;
        let p = theme::Palette::new(dark);
        let error = self.error.clone();
        let ws_raw = workspace_name(&self.root);
        let ws_name = humanize_workspace_name(&ws_raw);
        let mut retry = false;

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(p.canvas).inner_margin(24))
            .show(ctx, |ui| {
                let avail = ui.available_rect_before_wrap();
                let has_error = error.is_some();
                let card_w = avail
                    .width()
                    .min(if has_error { 520.0_f32 } else { 420.0_f32 })
                    .max(1.0_f32);
                let err_cap = has_error.then_some(((avail.height() - 250.0_f32).max(72.0_f32)) as i32);
                let height_id = egui::Id::new("stage-loading-card-h");
                let height_key = (error.clone(), !ws_name.is_empty(), card_w as i32, err_cap);
                let fallback_h = if has_error { 232.0_f32 } else { 124.0_f32 };
                let cached_h = ctx.data(|d| {
                    d.get_temp::<((Option<String>, bool, i32, Option<i32>), f32)>(height_id)
                        .and_then(|(k, h)| (k == height_key).then_some(h))
                });
                let sizing_pass = cached_h.is_none();
                let prev_h = cached_h.unwrap_or(fallback_h);
                let top_pad = if sizing_pass {
                    0.0_f32
                } else {
                    ((avail.height() - prev_h) * 0.5_f32).max(0.0_f32)
                };
                let left_pad = ((avail.width() - card_w) * 0.5_f32).max(0.0_f32);
                let card_rect = egui::Rect::from_min_max(
                    egui::pos2(avail.left() + left_pad, avail.top() + top_pad),
                    egui::pos2(
                        avail.left() + left_pad + card_w,
                        avail.bottom().max(avail.top() + top_pad + 1.0_f32),
                    ),
                );
                let inner_w = (card_w - 48.0_f32).max(1.0_f32);
                let mut card_builder = egui::UiBuilder::new()
                    .id_salt("stage-loading-card")
                    .max_rect(card_rect);
                if sizing_pass {
                    card_builder = card_builder.invisible().sizing_pass();
                }
                let card = ui.scope_builder(
                    card_builder,
                    |ui| {
                        let frame_resp = egui::Frame::new()
                            .fill(p.panel)
                            .stroke(Stroke::new(
                                1.0_f32,
                                if has_error {
                                    p.border_for(p.coral)
                                } else {
                                    p.border
                                },
                            ))
                            .corner_radius(egui::CornerRadius::same(12))
                            .shadow(p.shadow())
                            .inner_margin(egui::Margin::symmetric(24, 22))
                            .show(ui, |ui| {
                                ui.set_width(inner_w);
                                if let Some(err) = error.as_deref() {
                                    ui.vertical(|ui| {
                                        ui.spacing_mut().item_spacing.y = 8.0_f32;
                                        ui.label(design::caption(
                                            "WORKSPACE UNAVAILABLE",
                                            p.ink(p.coral),
                                        ));
                                        ui.label(design::safe_display(
                                            "Workspace data unavailable",
                                            22.0_f32,
                                            p.text,
                                        ));
                                        if !ws_name.is_empty() {
                                            ui.label(
                                                RichText::new(if ws_name != ws_raw {
                                                    format!("{ws_name} ({ws_raw})")
                                                } else {
                                                    ws_name.clone()
                                                })
                                                .monospace()
                                                .size(11.5_f32)
                                                .color(p.muted),
                                            );
                                        }
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(
                                                    "Persona Studio could not read or verify this workspace's ledger. Retry the connection, switch workspaces, or copy the diagnostics below.",
                                                )
                                                .size(12.5_f32)
                                                .color(p.muted),
                                            )
                                            .wrap(),
                                        );
                                        ui.add_space(2.0_f32);
                                        egui::Frame::new()
                                            .fill(p.field)
                                            .stroke(Stroke::new(0.8_f32, p.border))
                                            .corner_radius(egui::CornerRadius::same(8))
                                            .inner_margin(egui::Margin::symmetric(12, 10))
                                            .show(ui, |ui| {
                                                ui.set_width(ui.available_width());
                                                egui::ScrollArea::vertical()
                                                    .id_salt("stage-loading-error-body")
                                                    .auto_shrink([false, true])
                                                    .max_height((avail.height() - 250.0_f32).max(72.0_f32))
                                                    .show(ui, |ui| {
                                                        ui.add(
                                                            egui::Label::new(
                                                                RichText::new(err)
                                                                    .monospace()
                                                                    .size(11.8_f32)
                                                                    .color(ui.visuals().error_fg_color),
                                                            )
                                                            .wrap()
                                                            .selectable(true),
                                                        );
                                                    });
                                            });
                                        ui.add_space(4.0_f32);
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing = egui::vec2(8.0_f32, 6.0_f32);
                                            if theme::primary_btn(ui, "Retry")
                                                .on_hover_text("Reconnect to workspace data")
                                                .clicked()
                                            {
                                                retry = true;
                                            }
                                            if ui
                                                .add(
                                                    egui::Button::new("Switch workspace")
                                                        .wrap_mode(egui::TextWrapMode::Extend),
                                                )
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .on_hover_text("Open workspace library")
                                                .clicked()
                                            {
                                                actions.push(Action::Library);
                                            }
                                            if ui
                                                .add(
                                                    egui::Button::new("Copy diagnostics")
                                                        .wrap_mode(egui::TextWrapMode::Extend),
                                                )
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .on_hover_text("Copy workspace path and full error output")
                                                .clicked()
                                            {
                                                let diag = format!(
                                                    "Workspace: {}\nError: {}",
                                                    self.root.display(),
                                                    err
                                                );
                                                ui.ctx().copy_text(diag);
                                            }
                                        });
                                    });
                                } else {
                                    ui.vertical_centered(|ui| {
                                        ui.spacing_mut().item_spacing.y = 8.0_f32;
                                        let (spin_rect, _) = ui.allocate_exact_size(
                                            egui::Vec2::splat(22.0_f32),
                                            egui::Sense::hover(),
                                        );
                                        design::calm_spinner(ui, spin_rect, p.accent);
                                        ui.add_space(2.0_f32);
                                        ui.label(design::safe_display(
                                            "Opening workspace…",
                                            22.0_f32,
                                            p.text,
                                        ));
                                        if !ws_name.is_empty() {
                                            ui.label(
                                                RichText::new(&ws_name)
                                                    .monospace()
                                                    .size(12.0_f32)
                                                    .color(p.muted),
                                            );
                                        }
                                    });
                                }
                            });
                        if has_error && !sizing_pass {
                            let r = frame_resp.response.rect;
                            ui.painter().rect_filled(
                                egui::Rect::from_min_max(
                                    egui::pos2(r.left() + 10.0_f32, r.top() + 0.5_f32),
                                    egui::pos2(r.right() - 10.0_f32, r.top() + 3.5_f32),
                                ),
                                egui::CornerRadius::same(2),
                                p.ink(p.coral),
                            );
                        }
                        frame_resp
                    },
                );
                let actual_h = card.inner.response.rect.height();
                if sizing_pass {
                    let measured = if actual_h.is_finite() && actual_h > 0.0_f32 {
                        actual_h
                    } else {
                        fallback_h
                    };
                    ctx.data_mut(|d| {
                        d.insert_temp(height_id, (height_key.clone(), measured));
                        d.insert_temp(height_id.with("h"), measured);
                    });
                    ctx.request_discard("center stage loading card");
                } else {
                    let updated =
                        design::update_layout_height_bounded(ctx, height_id.with("h"), actual_h);
                    if (updated - prev_h).abs() > 1.0_f32 {
                        ctx.data_mut(|d| d.insert_temp(height_id, (height_key, updated)));
                    }
                }
                ui.expand_to_include_rect(avail);
            });

        if retry {
            self.error = None;
            self.notice.clear();
            self.polling = true;
            self.stop_monitor();
            self.poll(ctx);
            ctx.request_repaint();
        }
    }

    /// 5-zone studio top bar:
    /// 1. Left identity (monogram, SemiBold workspace switcher, optional scope, Ensemble Pulse Ribbon, transport, Local LLM / Google Colab route)
    /// 2. Inline Search / Command Palette trigger (`Ctrl+K` / `⌘K` tactile keycap)
    /// 3. Focal Studio navigation (borderless Work / Characters / Files / overflow)
    /// 4. Compact LLM / Token telemetry pill (clickable -> LLM API Tracker)
    /// 5. Right controls (subtle theme toggle, settings gear, primary `+ Brief ▾` split CTA)
    fn stage_top_bar(&mut self, ctx: &egui::Context, actions: &mut Actions) {
        let dark = self.layout.dark;
        let p = theme::Palette::new(dark);
        let viewport_w = ctx.content_rect().width().max(320.0_f32);
        let ready = !self.snapshot.status.is_null();
        let busy = self.busy;
        let running = self.running;
        let active_tool = self.tool;
        let can_start_run = self.can_start_run();
        let has_open_work = ready && self.stage.model.works.iter().any(|w| w.is_open());
        let invite_work: Option<String> = if has_open_work {
            let model = self.stage.model.as_ref();
            let has_eligible_persona = |w: &model::WorkNode| -> bool {
                model.personas.iter().any(|person| {
                    person.state != model::NowState::Retired
                        && !w.members.iter().any(|m| m == &person.id)
                        && !w.invited_members.iter().any(|m| m == &person.id)
                })
            };
            let active_work = self
                .stage
                .scope_work
                .as_deref()
                .and_then(|wid| model.work(wid))
                .filter(|w| w.is_open())
                .or_else(|| {
                    self.focus
                        .work(model)
                        .and_then(|wid| model.work(wid))
                        .filter(|w| w.is_open())
                })
                .or_else(|| {
                    (!self.work.is_empty())
                        .then_some(self.work.as_str())
                        .and_then(|wid| model.work(wid))
                        .filter(|w| w.is_open())
                })
                .or_else(|| model.works.iter().find(|w| w.is_open()));
            active_work
                .filter(|w| has_eligible_persona(w))
                .or_else(|| model.works.iter().find(|w| w.is_open() && has_eligible_persona(w)))
                .map(|w| w.id.clone())
        } else {
            None
        };
        let in_flight_colab_boot = ai_personas::colab_cli::in_flight_colab_boot_status();
        let starting_colab = matches!(
            &self.dialog,
            Some(Dialog::Settings(form)) if form.is_starting_colab()
        ) || in_flight_colab_boot.is_some();
        let stopping_colab = matches!(
            &self.dialog,
            Some(Dialog::Settings(form)) if form.is_stopping_colab()
        );
        let colab_boot_phase_elapsed_s = self
            .stage
            .track_colab_boot_phase_elapsed(in_flight_colab_boot.as_ref(), starting_colab);
        let featured_route_is_colab = ready
            .then(|| self.stage.model.workspace_route_label.as_deref())
            .flatten()
            .filter(|r| is_featured_route(r))
            .map(is_colab_route);
        if let Some(route_is_colab) = featured_route_is_colab {
            if route_is_colab && (starting_colab || stopping_colab) {
                self.stage.live_route_checked = None;
                if starting_colab {
                    self.stage.refresh_booting_colab_cache();
                } else {
                    self.stage.booting_colab_state = None;
                    self.stage.booting_colab_checked = None;
                }
                ctx.request_repaint_after(if in_flight_colab_boot.is_some() {
                    std::time::Duration::from_millis(500)
                } else {
                    std::time::Duration::from_secs(1)
                });
            } else {
                self.stage.booting_colab_state = None;
                self.stage.booting_colab_checked = None;
                self.stage.refresh_live_route_cache();
            }
        } else if in_flight_colab_boot.is_some() {
            self.stage.refresh_booting_colab_cache();
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        } else {
            self.stage.clear_inactive_colab_route_state();
        }
        let live_colab_bootstrapping = colab_idle_repaint_needed(
            featured_route_is_colab,
            self.stage
                .live_colab_state
                .as_ref()
                .map(|ms| ms.status.as_str()),
        );
        if live_colab_bootstrapping {
            ctx.request_repaint_after(std::time::Duration::from_secs(1));
        }
        let colab_topbar_status = if in_flight_colab_boot.is_some()
            || starting_colab
            || live_colab_bootstrapping
        {
            ColabTopbarStatus::Provisioning
        } else if stopping_colab {
            ColabTopbarStatus::Stopping
        } else if self.stage.live_colab_state.is_some() {
            ColabTopbarStatus::Running
        } else {
            ColabTopbarStatus::Stopped
        };
        let ws_raw_name = workspace_name(&self.root);
        let ws_name = humanize_workspace_name(&ws_raw_name);
        let shortcut = ctx.format_shortcut(&palette::SHORTCUT);
        let find_shortcut = if cfg!(target_os = "macos") {
            "⌘F"
        } else {
            "Ctrl+F"
        };
        let disabled_tip = if self.error.is_some() {
            "Workspace data unavailable."
        } else {
            "Waiting for workspace data…"
        };
        let tracker_summary = &self.llm_tracker.workspace_summary;
        let has_quota_alert = tracker_summary.has_actionable_quota_alert(false);
        let tuck_tracker_in_beacon = viewport_w < 960.0_f32;
        let model_for_tips = ready.then_some(self.stage.model.as_ref());

        let bar = egui::TopBottomPanel::top("stage-top")
            .exact_height(44.0_f32)
            .show_separator_line(false)
            .frame(egui::Frame::new().fill(p.panel).inner_margin(egui::Margin::symmetric(12, 6)))
            .show(ctx, |ui| {
                // Measure & paint right-anchored zones (Zone 5 + Zone 4 + Zone 3) FIRST so
                // left/center zones stay strictly within the remaining width budget and
                // `Studio ▾` can never be pushed off-screen.
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 7.0_f32;

                    // ── Zone 5: Right controls (visual L→R: Theme · Settings · + Brief ▾ when ready) ──
                    if ready {
                        paint_new_menu_button(
                            ui,
                            ready,
                            has_open_work,
                            invite_work.as_deref(),
                            viewport_w,
                            disabled_tip,
                            p,
                            dark,
                            actions,
                        );
                    }
                    if paint_topbar_icon_button(
                        ui,
                        Icon::Settings,
                        "Workspace & model settings",
                        || match model_for_tips.and_then(active_route_summary) {
                            Some(route) => format!("Workspace & model settings ({route})"),
                            None => "Workspace & model settings".to_owned(),
                        },
                        p,
                    ) {
                        actions.push(Action::Settings);
                    }
                    if paint_theme_icon_button(ui, dark, p) {
                        actions.push(Action::ToggleTheme);
                    }

                    // ── Zone 4: Compact LLM / Token telemetry pill (unified single Colab pill!) ──
                    let active_route_label =
                        model_for_tips.and_then(|m| m.workspace_route_label.as_deref());
                    let route_is_colab = active_route_label.is_some_and(is_colab_route);
                    let route_explicitly_non_colab =
                        active_route_label.is_some_and(|r| !is_colab_route(r));
                    let mut colab_merged_in_tracker = false;
                    let zone3_icon_reserve = 48.0_f32;
                    if ready {
                        let tracker_min_w = if has_quota_alert { 96.0_f32 } else { 114.0_f32 };
                        if (!tuck_tracker_in_beacon || has_quota_alert)
                            && ui.available_width()
                                >= tracker_min_w + 18.0_f32 + zone3_icon_reserve
                        {
                            top_bar_divider(ui, p);
                            let api_compact =
                                viewport_w < 1480.0_f32 || ui.available_width() < 260.0_f32;
                            if route_is_colab && !has_quota_alert {
                                colab_merged_in_tracker = true;
                            }
                            if paint_stage_tracker_pill(
                                ui,
                                &self.llm_tracker,
                                &self.root,
                                &self.canonical_root,
                                &mut self.stage.colab_receipt_cache,
                                route_is_colab,
                                route_explicitly_non_colab,
                                colab_topbar_status,
                                api_compact,
                                p,
                                dark,
                            ) {
                                if active_tool == Some(Tool::Usage) {
                                    actions.push(Action::CloseTool);
                                } else {
                                    actions.push(Action::OpenTool(Tool::Usage));
                                }
                            }
                        }
                    }

                    // ── Zone 3: Focal Studio navigation (always rendered when ready; expanded at 1440px) ──
                    let has_route_pill = ready
                        && viewport_w >= 1060.0_f32
                        && !colab_merged_in_tracker
                        && active_route_label.is_some_and(is_featured_route);
                    let has_active_acp = ready && !self.stage.model.active_workcells.is_empty();
                    let primary_model_label = ready
                        .then(|| {
                            primary_model_pill_label(
                                &self.stage.model,
                                self.stage.scope_work.as_deref(),
                            )
                        })
                        .flatten();
                    if ready {
                        top_bar_divider(ui, p);
                        let model = &self.stage.model;
                        let has_scope_switcher = model.works.len() > 1;
                        let is_scoped = self.stage.scope_work.is_some();
                        let expanded_threshold = 700.0_f32
                            + if has_scope_switcher {
                                if is_scoped {
                                    110.0_f32
                                } else {
                                    100.0_f32
                                }
                            } else {
                                0.0_f32
                            }
                            + if has_route_pill { 90.0_f32 } else { 0.0_f32 }
                            + if primary_model_label.is_some() && !has_route_pill {
                                95.0_f32
                            } else {
                                0.0_f32
                            }
                            + if has_active_acp { 140.0_f32 } else { 0.0_f32 };
                        let studio_mode = if ui.available_width() >= expanded_threshold + 210.0_f32
                        {
                            StudioNavMode::Expanded
                        } else if viewport_w >= 680.0_f32 && ui.available_width() >= 260.0_f32 {
                            StudioNavMode::CompactMenu
                        } else {
                            StudioNavMode::IconMenu
                        };
                        paint_focal_studio_nav(
                            ui,
                            model,
                            active_tool,
                            find_shortcut,
                            studio_mode,
                            p,
                            actions,
                        );
                    }

                    let left_w = (ui.available_width() - 8.0_f32).max(0.0_f32);
                    if left_w < 16.0_f32 {
                        return;
                    }
                    ui.allocate_ui_with_layout(
                        egui::vec2(left_w, ui.available_height()),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.set_clip_rect(ui.clip_rect().intersect(ui.max_rect()));
                            ui.spacing_mut().item_spacing.x = if viewport_w < 1040.0_f32 {
                                6.0_f32
                            } else {
                                8.0_f32
                            };

                            // ── Zone 1: Left identity (Monogram + pixel-fit humanized workspace switcher + Ensemble Pulse Ribbon) ──
                            paint_studio_monogram(ui, p);
                            let zone2_reserve = 74.0_f32;
                            let zone1_budget = (left_w - zone2_reserve).max(0.0_f32);
                            let scoped_penalty = if ready && self.stage.scope_work.is_some() {
                                110.0_f32
                            } else if ready && self.stage.model.works.len() > 1 {
                                60.0_f32
                            } else {
                                0.0_f32
                            };
                            let ws_budget = (zone1_budget - scoped_penalty).max(0.0_f32);
                            let ws_max_w =
                                (ws_budget * 0.42_f32).clamp(96.0_f32, WORKSPACE_SLUG_MAX_W);
                            if paint_workspace_switcher(
                                ui,
                                &ws_name,
                                &ws_raw_name,
                                ws_max_w,
                                viewport_w,
                                p,
                            ) {
                                actions.push(Action::Library);
                            }

                            if ready {
                                let model = &self.stage.model;
                                // Quiet work scope switcher (only when multiple works exist).
                                if model.works.len() > 1 && ui.available_width() >= 96.0_f32 {
                                    let downstream_zone1_min = 210.0_f32
                                        + if has_route_pill || primary_model_label.is_some() {
                                            110.0_f32
                                        } else {
                                            0.0_f32
                                        }
                                        + if has_active_acp { 100.0_f32 } else { 0.0_f32 };
                                    let scope_budget = (ui.available_width()
                                        - zone2_reserve
                                        - downstream_zone1_min)
                                        .max(0.0_f32);
                                    paint_scope_switcher(
                                        ui,
                                        model,
                                        self.stage.scope_work.as_deref(),
                                        viewport_w,
                                        scope_budget,
                                        p,
                                        dark,
                                        actions,
                                    );
                                }

                                top_bar_divider(ui, p);

                                let beacon_whisper_min =
                                    if has_route_pill || has_active_acp {
                                        360.0_f32
                                    } else {
                                        240.0_f32
                                    } + zone2_reserve;
                                let show_beacon_whisper = viewport_w >= 1140.0_f32
                                    && ui.available_width() >= beacon_whisper_min;
                                let show_live_rate = ui.available_width() >= 116.0_f32;
                                if paint_live_status_beacon(
                                    ui,
                                    model,
                                    self.stage.scope_work.as_deref(),
                                    running,
                                    &self.stage.stream,
                                    show_beacon_whisper,
                                    show_live_rate,
                                    tuck_tracker_in_beacon.then_some(tracker_summary),
                                    p,
                                    dark,
                                ) {
                                    actions.push(Action::ToggleMindStream);
                                }

                                paint_smart_transport(
                                    ui,
                                    model,
                                    self.stage.scope_work.as_deref(),
                                    busy,
                                    running,
                                    has_open_work,
                                    can_start_run,
                                    viewport_w,
                                    p,
                                    dark,
                                    actions,
                                );

                                // Live ACP workcells pill (high visibility whenever any ACP workcell is active)
                                if has_active_acp {
                                    let acp_budget =
                                        (ui.available_width() - zone2_reserve - 8.0_f32).max(0.0_f32);
                                    if paint_live_acp_pill(ui, model, acp_budget, p, dark) {
                                        actions.push(Action::OpenMindStream);
                                    }
                                }

                                // Dynamic Local LLM / Google Colab route pill OR clean compact Primary Model pill
                                let mut route_showed_model = false;
                                if has_route_pill && ui.available_width() >= zone2_reserve + 96.0_f32
                                {
                                    if let Some(route) = model
                                        .workspace_route_label
                                        .as_deref()
                                        .filter(|r| is_featured_route(r))
                                    {
                                        let route_state = RoutePillState {
                                            live_colab: self.stage.live_colab_state.as_ref(),
                                            booting_colab: self.stage.booting_colab_state.as_ref(),
                                            live_local: self.stage.live_local_state.as_ref(),
                                            colab_live: self.llm_tracker.colab_live.as_ref(),
                                            in_flight_colab_boot: in_flight_colab_boot.as_ref(),
                                            colab_boot_phase_elapsed_s,
                                            starting_colab,
                                            stopping_colab,
                                            viewport_w,
                                        };
                                        let (clicked, showed_model) = paint_route_pill(
                                            ui,
                                            route,
                                            model,
                                            &route_state,
                                            p,
                                            dark,
                                        );
                                        route_showed_model = showed_model;
                                        if clicked {
                                            actions.push(Action::Settings);
                                        }
                                    }
                                }
                                if !route_showed_model {
                                    if let Some(ref short_lbl) = primary_model_label {
                                        let model_budget =
                                            (ui.available_width() - zone2_reserve - 8.0_f32)
                                                .max(0.0_f32);
                                        if model_budget >= 64.0_f32
                                            && paint_primary_model_pill(
                                                ui,
                                                short_lbl,
                                                &self.stage.model,
                                                self.stage.scope_work.as_deref(),
                                                model_budget,
                                                p,
                                                dark,
                                            )
                                        {
                                            actions.push(Action::Settings);
                                        }
                                    }
                                }
                            }

                            // ── Zone 2: Inline Search / Command Palette trigger (hidden when !ready) ──
                            if ready && ui.available_width() >= zone2_reserve {
                                top_bar_divider(ui, p);
                                if paint_command_trigger(
                                    ui,
                                    &shortcut,
                                    viewport_w,
                                    ui.available_width(),
                                    ready,
                                    disabled_tip,
                                    p,
                                ) {
                                    actions.push(Action::Palette);
                                }
                            }
                        },
                    );
                });
            });
        let r = bar.response.rect;
        let mut top_chrome_bottom = r.bottom();
        ctx.layer_painter(bar.response.layer_id).line_segment(
            [
                egui::pos2(r.left(), r.bottom() - 0.5_f32),
                egui::pos2(r.right(), r.bottom() - 0.5_f32),
            ],
            Stroke::new(1.0_f32, p.border),
        );

        // Single merged conditional alert strip (zero stacked top bars: Error > Quota > Notice).
        const NOTICE_AUTO_DISMISS: std::time::Duration = std::time::Duration::from_secs(7);
        if self.notice.is_empty() {
            self.stage.last_notice_text = None;
            self.stage.notice_shown_at = None;
        }
        enum TopAlert {
            Error(String),
            Quota {
                provider: String,
                msg: String,
                free_note: String,
            },
            Notice(String),
        }
        let active_quota = self
            .llm_tracker
            .workspace_summary
            .has_actionable_quota_alert(false)
            .then(|| {
                self.llm_tracker
                    .workspace_summary
                    .active_quota_alert
                    .clone()
                    .or_else(|| {
                        self.llm_tracker
                            .workspace_summary
                            .colab_low_cu_alert
                            .then(|| {
                                self.llm_tracker
                                    .workspace_summary
                                    .colab_live_balance_cu
                                    .map(|b| format!("Only {b:.1} Google Colab Compute Units left."))
                                    .unwrap_or_else(|| {
                                        "Google Colab Compute Units balance is critically low."
                                            .to_owned()
                                    })
                            })
                    })
            })
            .flatten()
            .filter(|msg| self.quota_banner_dismissed.as_deref() != Some(msg.as_str()));
        let alert = if let Some(err) = self.error.clone().filter(|_| ready) {
            Some(TopAlert::Error(err))
        } else if let Some(quota_msg) = active_quota {
            let provider = self
                .llm_tracker
                .workspace_summary
                .active_quota_provider
                .clone()
                .unwrap_or_else(|| {
                    if self.llm_tracker.workspace_summary.colab_low_cu_alert {
                        "Google Colab".to_owned()
                    } else {
                        "Model provider".to_owned()
                    }
                });
            let free_note = self
                .llm_tracker
                .workspace_summary
                .free_reqs_today
                .filter(|_| {
                    self.llm_tracker
                        .workspace_summary
                        .active_quota_is_openrouter_free
                        && !self.llm_tracker.workspace_summary.colab_low_cu_alert
                })
                .map(|(used, cap, hit)| {
                    if hit && used < cap {
                        format!(" ({cap}/{cap} daily cap hit · {used} logged here)")
                    } else if hit {
                        format!(" ({cap}/{cap} daily cap hit · UTC)")
                    } else {
                        format!(" ({used}/{cap} free reqs today UTC)")
                    }
                })
                .unwrap_or_default();
            Some(TopAlert::Quota {
                provider,
                msg: quota_msg,
                free_note,
            })
        } else if !self.notice.is_empty() {
            let now = std::time::Instant::now();
            if self.stage.last_notice_text.as_deref() != Some(self.notice.as_str()) {
                self.stage.last_notice_text = Some(self.notice.clone());
                self.stage.notice_shown_at = Some(now);
            }
            let elapsed = self
                .stage
                .notice_shown_at
                .map_or(std::time::Duration::ZERO, |t| now.saturating_duration_since(t));
            if elapsed >= NOTICE_AUTO_DISMISS {
                self.notice.clear();
                self.stage.last_notice_text = None;
                self.stage.notice_shown_at = None;
                ctx.request_repaint();
                None
            } else {
                let remaining = NOTICE_AUTO_DISMISS.saturating_sub(elapsed);
                ctx.request_repaint_after(remaining.max(std::time::Duration::from_millis(50)));
                Some(TopAlert::Notice(self.notice.clone()))
            }
        } else {
            None
        };

        if let Some(alert) = alert {
            let (tone, mix_dark, mix_light, tag, dismiss_tip) = match &alert {
                TopAlert::Error(_) => (p.coral, 0.085_f32, 0.055_f32, "ERROR", "Dismiss"),
                TopAlert::Quota { .. } => (
                    p.coral,
                    0.13_f32,
                    0.085_f32,
                    "QUOTA LIMIT",
                    "Dismiss quota banner",
                ),
                TopAlert::Notice(_) => (p.teal, 0.085_f32, 0.055_f32, "NOTICE", "Dismiss"),
            };
            let strip_bg = p
                .panel
                .lerp_to_gamma(tone, if dark { mix_dark } else { mix_light });
            let tone_ink = p.ink_on(tone, strip_bg);
            let mut dismiss = false;
            let alert_bar = egui::TopBottomPanel::top("stage-alert")
                .show_separator_line(false)
                .frame(
                    egui::Frame::new()
                        .fill(strip_bg)
                        .inner_margin(egui::Margin {
                            left: 16,
                            right: 12,
                            top: 5,
                            bottom: 5,
                        }),
                )
                .show(ctx, |ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        if paint_close_icon_button(ui, 20.0_f32, dismiss_tip, p) {
                            dismiss = true;
                        }
                        if matches!(alert, TopAlert::Quota { .. }) {
                            if viewport_w >= 720.0_f32
                                && ui
                                    .add(
                                        egui::Button::new(
                                            design::medium("Switch provider", 11.5_f32)
                                                .color(p.text),
                                        )
                                        .fill(p.panel)
                                        .stroke(Stroke::new(0.85_f32, p.hairline))
                                        .corner_radius(6)
                                        .min_size(egui::vec2(0.0_f32, 22.0_f32)),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                            {
                                actions.push(Action::Settings);
                            }
                            let btn_bg = strip_bg.lerp_to_gamma(p.coral, 0.18_f32);
                            let btn_ink = p.ink_on(p.coral, btn_bg);
                            if ui
                                .add(
                                    egui::Button::new(
                                        design::semibold(
                                            if viewport_w < 840.0_f32 {
                                                "API Tracker"
                                            } else {
                                                "Open API Tracker"
                                            },
                                            11.5_f32,
                                        )
                                        .color(btn_ink),
                                    )
                                    .fill(btn_bg)
                                    .stroke(Stroke::new(0.85_f32, p.border_for(p.coral)))
                                    .corner_radius(6)
                                    .min_size(egui::vec2(0.0_f32, 22.0_f32)),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                actions.push(Action::OpenTool(Tool::Usage));
                            }
                        }
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 7.0_f32;
                            ui.label(design::caption(tag, tone_ink));
                            match &alert {
                                TopAlert::Error(message) => {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(message)
                                                .size(12.0_f32)
                                                .color(tone_ink),
                                        )
                                        .wrap()
                                        .selectable(true),
                                    );
                                }
                                TopAlert::Notice(message) => {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(message)
                                                .size(12.0_f32)
                                                .color(p.text),
                                        )
                                        .wrap()
                                        .selectable(false),
                                    );
                                }
                                TopAlert::Quota {
                                    provider,
                                    msg,
                                    free_note,
                                } => {
                                    let short: String = msg.chars().take(130).collect();
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(format!(
                                                "{provider}{free_note}: {short}"
                                            ))
                                            .size(11.5_f32)
                                            .color(p.text),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(msg);
                                }
                            }
                        });
                    });
                });
            let nr = alert_bar.response.rect;
            top_chrome_bottom = top_chrome_bottom.max(nr.bottom());
            let np = ctx.layer_painter(alert_bar.response.layer_id);
            np.rect_filled(
                egui::Rect::from_min_max(
                    egui::pos2(nr.left(), nr.top()),
                    egui::pos2(nr.left() + 3.0_f32, nr.bottom()),
                ),
                0.0_f32,
                tone_ink,
            );
            np.line_segment(
                [
                    egui::pos2(nr.left(), nr.bottom() - 0.5_f32),
                    egui::pos2(nr.right(), nr.bottom() - 0.5_f32),
                ],
                Stroke::new(1.0_f32, p.hairline.lerp_to_gamma(tone_ink, 0.28_f32)),
            );
            if dismiss {
                match alert {
                    TopAlert::Error(_) => self.error = None,
                    TopAlert::Quota { msg, .. } => self.quota_banner_dismissed = Some(msg),
                    TopAlert::Notice(_) => {
                        self.notice.clear();
                        self.stage.last_notice_text = None;
                        self.stage.notice_shown_at = None;
                    }
                }
                ctx.request_repaint();
            }
        }
        self.stage.top_chrome_bottom = top_chrome_bottom;
    }

    /// Align per-tool selections (`work`, `persona`, `layout.delivery`, inbox)
    /// to the current Stage `Focus` without opening any floating sheet.
    fn sync_selection_from_focus(&mut self) {
        let model = self.stage.model.clone();
        let focus_work = match (&self.focus, self.stage.scope_work.as_deref()) {
            (Focus::Persona(_), Some(sw)) if !sw.is_empty() => {
                (sw != self.work).then(|| sw.to_owned())
            }
            _ => self
                .focus
                .work(&model)
                .filter(|w| !w.is_empty() && *w != self.work)
                .map(str::to_owned),
        };
        if let Some(work) = focus_work {
            self.select_activity(&work);
        }
        match self.focus.clone() {
            Focus::Persona(id) => self.persona = id,
            Focus::Outcome(r) => {
                let owner = model
                    .outcome(&r)
                    .map(|o| o.owner.as_str())
                    .filter(|owner| !owner.is_empty() && model.persona(owner).is_some())
                    .or_else(|| {
                        self.records("outcomes")
                            .iter()
                            .find(|o| inbox::handle(o) == r)
                            .map(|o| s(&o["body"], "owner"))
                            .filter(|owner| !owner.is_empty() && model.persona(owner).is_some())
                    })
                    .map(str::to_owned);
                if let Some(owner) = owner {
                    self.persona = owner;
                }
            }
            Focus::Delivery(r) => {
                if let Some(owner) = model
                    .delivery(&r)
                    .map(|d| d.owner.as_str())
                    .filter(|owner| !owner.is_empty() && model.persona(owner).is_some())
                {
                    self.persona = owner.to_owned();
                }
                self.layout.delivery = r;
            }
            Focus::Event(seq) => {
                if let Some(e) = model.entry(seq).filter(|e| model.persona(&e.actor).is_some()) {
                    self.persona = e.actor.clone();
                }
            }
            Focus::Request(r) => {
                if let Some(id) = request_id(&r) {
                    self.align_human_request(id);
                }
            }
            Focus::None | Focus::Work(_) => {}
        }
    }

    fn align_human_request(&mut self, id: &str) {
        let prev_work = self.work.clone();
        let prev_persona = self.persona.clone();
        self.select_human_request(id);
        if self.work.is_empty() {
            self.work = prev_work;
        }
        if self.persona.is_empty() {
            self.persona = prev_persona;
        }
    }

    /// Change focus and align the per-tool selection (`work`, `persona`,
    /// delivery, inbox) so any deep tool opens on the same thing.
    pub(super) fn set_focus(&mut self, focus: Focus) {
        let out_of_scope = self.stage.scope_work.as_deref().is_some_and(|sw| match &focus {
            Focus::None => false,
            Focus::Persona(id) => !persona_in_work_scope(&self.stage.model, id, sw),
            other => other
                .work(&self.stage.model)
                .is_some_and(|fw| !fw.is_empty() && fw != sw),
        });
        if out_of_scope {
            self.stage.scope_work = None;
        }
        self.focus = focus;
        self.sync_selection_from_focus();
    }

    fn prioritize_for_tool(&self, tool: Tool) {
        let h = &self.snapshot.hydration;
        if h.is_complete() {
            return;
        }
        let prio = match tool {
            Tool::Artifacts if !h.assets_complete => Some(data::BackfillPriority::Assets),
            Tool::Delivery | Tool::Inbox | Tool::Usage if !h.status_complete => {
                Some(data::BackfillPriority::FullStatus)
            }
            Tool::Character | Tool::Atlas | Tool::Profile | Tool::Activity
                if !h.decisions_complete =>
            {
                Some(data::BackfillPriority::Decisions)
            }
            _ => None,
        };
        if let Some(prio) = prio {
            self.prioritize_backfill(prio);
        }
    }

    /// Open a deep tool for the current focus.
    pub(super) fn open_tool(&mut self, tool: Tool) {
        self.delivery_reader.close();
        self.prioritize_for_tool(tool);
        self.sync_selection_from_focus();
        match tool {
            Tool::Activity if !self.work.is_empty() => {
                let work = self.work.clone();
                self.live_board.show_activity(&work);
                if let Focus::Event(seq) = self.focus {
                    self.live_board.show_event(&work, seq, self.cursor);
                }
            }
            Tool::Delivery => {
                self.ensure_delivery_selection();
            }
            Tool::Profile => {
                if self.persona.is_empty()
                    || self.stage.model.persona(&self.persona).is_none()
                {
                    if let Some(first) = self.stage.model.personas.first() {
                        self.persona = first.id.clone();
                    }
                }
                if !self.persona.is_empty() {
                    self.profile_view = people::ProfileView::Overview;
                    self.align_profile_activity();
                }
            }
            Tool::Character
                if self.persona.is_empty()
                    || self.stage.model.persona(&self.persona).is_none() =>
            {
                if let Some(first) = self.stage.model.personas.first() {
                    self.persona = first.id.clone();
                }
            }
            Tool::Inbox => {
                let id = match &self.focus {
                    Focus::Request(r) => request_id(r).map(str::to_owned),
                    _ => None,
                };
                if let Some(id) = id {
                    self.show_human_request(&id);
                } else {
                    self.inbox.list();
                }
            }
            Tool::Agreements if !self.work.is_empty() => {
                self.show_agreements(None);
            }
            Tool::Artifacts => {
                self.stage.artifacts_sidebar_open = true;
                self.stage.artifacts_sidebar_init = true;
            }
            _ => {}
        }
        self.tool = Some(tool);
    }

    /// Ensure `self.layout.delivery` resolves to an existing delivery edition in
    /// the workspace snapshot before opening or painting the Delivery desk.
    fn ensure_delivery_selection(&mut self) {
        if !self.layout.delivery.is_empty() && self.selected_home_package().is_some() {
            return;
        }
        if let Some((reference, work, owner)) = self.default_delivery_selection() {
            if !work.is_empty() && work != self.work {
                self.select_activity(&work);
            }
            if !owner.is_empty() && self.stage.model.persona(&owner).is_some() {
                self.persona = owner;
            }
            self.layout.delivery = reference;
        }
    }

    /// Pick the latest available delivery from the workspace snapshot, matching
    /// the top card shown in Stage column `03 Deliverables` (respecting active
    /// work scope and current focus when available).
    fn default_delivery_selection(&self) -> Option<(String, String, String)> {
        let records = self.records("deliveries");
        if records.is_empty() {
            return None;
        }
        let model = &self.stage.model;
        let scope_work = self.stage.scope_work.as_deref();
        let scoped = |d: &&model::DeliveryNode| scope_work.is_none_or(|wid| d.work == wid);
        let focus_match = match &self.focus {
            Focus::Delivery(r) => model.delivery(r),
            Focus::Persona(pid) => model
                .deliveries
                .iter()
                .filter(scoped)
                .find(|d| d.owner == *pid),
            Focus::Work(wid) => model
                .deliveries
                .iter()
                .filter(scoped)
                .find(|d| d.work == *wid),
            Focus::Outcome(oref) => model.outcome(oref).and_then(|o| {
                model
                    .deliveries
                    .iter()
                    .filter(scoped)
                    .find(|d| !o.owner.is_empty() && d.owner == o.owner && d.work == o.work)
                    .or_else(|| {
                        model
                            .deliveries
                            .iter()
                            .filter(scoped)
                            .find(|d| d.work == o.work)
                    })
            }),
            Focus::Event(seq) => model.entry(*seq).and_then(|e| {
                model
                    .deliveries
                    .iter()
                    .filter(scoped)
                    .find(|d| d.work == e.work)
            }),
            Focus::Request(r) => model.need(r).and_then(|n| n.work.as_deref()).and_then(|wid| {
                model
                    .deliveries
                    .iter()
                    .filter(scoped)
                    .find(|d| d.work == wid)
            }),
            Focus::None => None,
        };
        let picked = focus_match
            .or_else(|| model.deliveries.iter().find(scoped))
            .or_else(|| model.deliveries.first());
        if let Some(d) = picked {
            if records.iter().any(|rec| inbox::handle(rec) == d.reference) {
                return Some((d.reference.clone(), d.work.clone(), d.owner.clone()));
            }
        }
        let rec = self
            .home_index
            .deliveries
            .first()
            .and_then(|&idx| records.get(idx))
            .or_else(|| records.first())?;
        Some((
            inbox::handle(rec),
            s(&rec["body"], "work").to_owned(),
            s(&rec["body"], "owner").to_owned(),
        ))
    }

    /// Switch between sibling tools inside an open sheet without snapping
    /// the sheet's active work/persona back to Stage focus.
    fn switch_sheet_tool(&mut self, tool: Tool) {
        self.delivery_reader.close();
        self.prioritize_for_tool(tool);
        match tool {
            Tool::Activity if !self.work.is_empty() => {
                let work = self.work.clone();
                self.live_board.show_activity(&work);
                self.tool = Some(Tool::Activity);
            }
            Tool::Agreements => {
                self.show_agreements(None);
            }
            Tool::Profile => {
                if !self.persona.is_empty() {
                    self.profile_view = people::ProfileView::Overview;
                    self.align_profile_activity();
                }
                self.tool = Some(Tool::Profile);
            }
            other => self.tool = Some(other),
        }
    }

    fn can_dismiss_tool_sheet(&self, ctx: &egui::Context) -> bool {
        let scrim_layer = egui::LayerId::new(egui::Order::Middle, egui::Id::new(TOOL_SCRIM_ID));
        let sheet_layer = self
            .tool
            .map(|t| egui::LayerId::new(egui::Order::Foreground, egui::Id::new(tool_sheet_id(t))));
        let reader_scrim_layer =
            egui::LayerId::new(egui::Order::Middle, egui::Id::new(DELIVERY_READER_SCRIM_ID));
        let reader_sheet_layer =
            egui::LayerId::new(egui::Order::Foreground, egui::Id::new(DELIVERY_READER_SHEET_ID));
        !self.stage.palette.open
            && self.dialog.is_none()
            && !self.workspace_find.open
            && !self.file_history.is_open()
            && !self.command_bench.open
            && self.print_preview.is_none()
            && self.export_dialog.is_none()
            && self.intake.is_none()
            && self.finding_notice.is_none()
            && self.role_receipts.is_none()
            && self.rejection.is_none()
            && !self.requested_activities.is_open()
            && !egui::Popup::is_any_open(ctx)
            && ctx.memory(|m| {
                let areas = m.areas();
                m.top_modal_layer().is_none()
                    && !areas.visible_layer_ids().into_iter().any(|layer| {
                        matches!(layer.order, egui::Order::Middle | egui::Order::Foreground)
                            && layer != scrim_layer
                            && Some(layer) != sheet_layer
                            && !is_tool_sheet_layer(layer)
                            && !self.stage.sheet_owned_sublayers.contains(&layer)
                            && areas
                                .parent_layer(layer)
                                .is_none_or(|parent| {
                                    Some(parent) != sheet_layer && !is_tool_sheet_layer(parent)
                                })
                            && layer != reader_scrim_layer
                            && layer != reader_sheet_layer
                            && !self.stage.reader_owned_sublayers.contains(&layer)
                            && areas.parent_layer(layer) != Some(reader_sheet_layer)
                    })
            })
    }

    pub(super) fn close_tool_sheet(&mut self, ctx: &egui::Context) {
        self.tool = None;
        self.stage.artifacts_sidebar_init = false;
        self.stage.last_sheet_tool = None;
        self.stage.sheet_restore_rect = None;
        self.stage.sheet_restore_pending = false;
        self.delivery_desk.close_overlay();
        self.delivery_desk.set_return("", None);
        self.file_history = Default::default();
        ctx.request_repaint();
    }

    fn apply_stage_actions(&mut self, ctx: &egui::Context, actions: Actions) {
        for action in actions.0 {
            match action {
                Action::OpenTool(tool) => {
                    self.stage.palette.open = false;
                    self.workspace_find.close();
                    self.command_bench.open = false;
                    if self.tool.is_some_and(|prev| prev != tool) {
                        self.delivery_desk.close_overlay();
                        self.delivery_desk.set_return("", None);
                        self.file_history = Default::default();
                    }
                    self.open_tool(tool);
                    ctx.request_repaint();
                }
                Action::CloseTool => {
                    self.stage.palette.open = false;
                    self.workspace_find.close();
                    self.command_bench.open = false;
                    self.close_tool_sheet(ctx);
                }
                Action::OpenResource(r) => {
                    self.delivery_reader.close();
                    self.stage.artifacts_sidebar_init = false;
                    self.open_resource(ctx, r);
                }
                Action::OpenDeliveryReader { reference, artifact } => {
                    self.open_delivery_reader(ctx, &reference, artifact.as_deref());
                }
                Action::PrefetchDelivery(reference) => {
                    if let Some(d) = self
                        .stage
                        .model
                        .deliveries
                        .iter()
                        .find(|d| d.reference == reference)
                    {
                        self.delivery_reader.prefetch(d, ctx);
                    }
                }
                Action::Run => self.start_follow(ctx, None),
                Action::FinishRun => match &self.runner_observation {
                    ai_personas::neural::live::RunnerObservation::Observed { session, .. } => {
                        let session = session.id.clone();
                        self.command(ctx, Command::FinishRun { session });
                    }
                    _ => self.finish_following(),
                },
                Action::Pause => self.command(
                    ctx,
                    Command::Control {
                        scope: "global".into(),
                        state: "paused".into(),
                        reason: "Operator paused scheduling from the Stage".into(),
                    },
                ),
                Action::Drain => self.command(
                    ctx,
                    Command::Control {
                        scope: "admission".into(),
                        state: "paused".into(),
                        reason: "Operator paused new call admission (drain) from the Stage".into(),
                    },
                ),
                Action::CancelGlobal => self.command(
                    ctx,
                    Command::Control {
                        scope: "global".into(),
                        state: "canceled".into(),
                        reason: "Operator canceled global scheduling from the Stage".into(),
                    },
                ),
                Action::PauseWork(work) => self.command(
                    ctx,
                    Command::Control {
                        scope: format!("work:{work}"),
                        state: "paused".into(),
                        reason: "Operator paused work scheduling from the Stage".into(),
                    },
                ),
                Action::CancelWork(work) => self.command(
                    ctx,
                    Command::Control {
                        scope: format!("work:{work}"),
                        state: "canceled".into(),
                        reason: "Operator canceled work scheduling from the Stage".into(),
                    },
                ),
                Action::PausePersona(id) => self.command(
                    ctx,
                    Command::Control {
                        scope: format!("persona:{id}"),
                        state: "paused".into(),
                        reason: "Operator paused persona from Stage".into(),
                    },
                ),
                Action::CancelPersona(id) => self.command(
                    ctx,
                    Command::Control {
                        scope: format!("persona:{id}"),
                        state: "canceled".into(),
                        reason: "Operator canceled persona scheduling from Stage".into(),
                    },
                ),
                Action::Enable(scope) => self.command(
                    ctx,
                    Command::Control {
                        reason: format!("Operator enabled scheduling for {scope} from the Stage"),
                        scope,
                        state: "running".into(),
                    },
                ),
                Action::ResumeAll => {
                    if let Some(wid) = self.stage.scope_work.clone() {
                        if self.work != wid {
                            self.select_activity(&wid);
                        }
                    } else {
                        let work_has_resumable = |wid: &str| {
                            self.stage.model.work(wid).is_some_and(|w| {
                                w.is_open()
                                    && w.members.iter().any(|m| {
                                        self.stage.model.persona(m).is_some_and(|p| {
                                            matches!(
                                                p.state,
                                                model::NowState::Waiting
                                                    | model::NowState::Stopped
                                            )
                                        })
                                    })
                            })
                        };
                        if !work_has_resumable(&self.work) {
                            let fallback = self
                                .stage
                                .model
                                .works
                                .iter()
                                .find(|w| work_has_resumable(&w.id))
                                .or_else(|| self.stage.model.works.iter().find(|w| w.is_open()))
                                .map(|w| w.id.clone());
                            if let Some(wid) = fallback {
                                self.select_activity(&wid);
                            }
                        }
                    }
                    self.review_resume_all();
                }
                Action::ResumeAllIn(work) => {
                    if !work.is_empty() && self.work != work {
                        self.select_activity(&work);
                    }
                    self.review_resume_all();
                }
                Action::ResumePersona => self.dialog = Some(self.resume_dialog()),
                Action::ResumePersonaIn { work, persona } => {
                    if !work.is_empty() && self.work != work {
                        self.select_activity(&work);
                    }
                    if !persona.is_empty() {
                        self.persona = persona;
                    }
                    self.dialog = Some(self.resume_dialog());
                }
                Action::NewBrief => {
                    self.stage.palette.open = false;
                    self.dialog = Some(Dialog::activity(false));
                    ctx.request_repaint();
                }
                Action::AmendBrief => {
                    self.stage.palette.open = false;
                    self.amend_brief();
                    ctx.request_repaint();
                }
                Action::NewConversation => {
                    self.stage.palette.open = false;
                    self.dialog = Some(Dialog::activity(true));
                    ctx.request_repaint();
                }
                Action::NewPersona => {
                    self.stage.palette.open = false;
                    self.dialog = Some(Dialog::persona(&self.persona));
                    ctx.request_repaint();
                }
                Action::InviteToWork { work, persona } => {
                    self.stage.palette.open = false;
                    let resolved_work = work
                        .filter(|w| !w.trim().is_empty())
                        .or_else(|| {
                            self.stage
                                .scope_work
                                .as_deref()
                                .filter(|wid| {
                                    self.stage.model.work(wid).is_some_and(|w| w.is_open())
                                })
                                .map(str::to_owned)
                        })
                        .or_else(|| {
                            self.focus
                                .work(&self.stage.model)
                                .filter(|wid| {
                                    self.stage.model.work(wid).is_some_and(|w| w.is_open())
                                })
                                .map(str::to_owned)
                        })
                        .or_else(|| {
                            (!self.work.is_empty())
                                .then_some(self.work.as_str())
                                .filter(|wid| {
                                    self.stage.model.work(wid).is_some_and(|w| w.is_open())
                                })
                                .map(str::to_owned)
                        })
                        .or_else(|| {
                            self.stage
                                .model
                                .works
                                .iter()
                                .find(|w| w.is_open())
                                .map(|w| w.id.clone())
                        });
                    if let Some(wid) = resolved_work {
                        if self.work != wid {
                            self.select_activity(&wid);
                        }
                        if persona.is_none() {
                            if let Focus::Persona(focused_pid) = &self.focus {
                                self.persona = focused_pid.clone();
                            }
                        }
                        let mut dlg = self.participation_dialog(dialogs::Action::Invite);
                        if let Dialog::Participation { person, title, .. } = &mut dlg {
                            if let Some(pid) = persona.filter(|p| !p.trim().is_empty()) {
                                *person = pid;
                            }
                            if title.as_str() == "Your workspace" {
                                if let Some(w) = self.stage.model.work(&wid) {
                                    if !w.title.trim().is_empty() {
                                        *title = w.title.clone();
                                    }
                                }
                            }
                        }
                        self.error = None;
                        self.dialog = Some(dlg);
                    } else {
                        self.error =
                            Some("No open work is available to invite a persona to.".into());
                    }
                    ctx.request_repaint();
                }
                Action::Message { work, persona } => {
                    self.delivery_reader.close();
                    self.open_home_message(&work, &persona);
                }
                Action::SendMessage { work, persona, text } => {
                    let text = text.trim().to_owned();
                    if !text.is_empty() {
                        let draft_persona = if persona.is_empty() {
                            "*".to_owned()
                        } else {
                            persona.clone()
                        };
                        let (target, start_after_msg) = if persona.is_empty() || persona == "*" {
                            let members: Vec<String> = self
                                .stage
                                .model
                                .work(&work)
                                .map(|w| w.members.clone())
                                .unwrap_or_default();
                            if members.is_empty() {
                                self.error =
                                    Some("No personas have joined this work yet.".into());
                                continue;
                            }
                            let start = self
                                .paused_controls_for_target(&work, None)
                                .is_empty()
                                && members.iter().any(|m| {
                                    self.paused_controls_for_target(&work, Some(m)).is_empty()
                                });
                            ("*".to_owned(), start)
                        } else {
                            let start = self
                                .paused_controls_for_target(&work, Some(&persona))
                                .is_empty();
                            (persona, start)
                        };
                        let fingerprint = format!(
                            "stage-msg:{}:{}:{}:{}",
                            self.operator.trim(),
                            work,
                            target,
                            text
                        );
                        let req_id = match self
                            .stage
                            .stable_request_id("stage-message", &fingerprint)
                        {
                            Ok(id) => id,
                            Err(e) => {
                                self.error = Some(e.to_string());
                                continue;
                            }
                        };
                        self.stage.pending_msg_draft =
                            Some((draft_persona, work.clone(), text.clone()));
                        self.stage.pending_request_fingerprint = Some(fingerprint);
                        self.dispatch(
                            ctx,
                            Command::Message {
                                work,
                                persona: target,
                                text,
                                files: Default::default(),
                                reply_to: None,
                                delivery: None,
                            },
                            Some(req_id),
                            start_after_msg,
                        );
                        self.notice = "Sending message…".into();
                    }
                }
                Action::ReviewDelivery { delivery, brief, reject, reason } => {
                    let head = self
                        .stage
                        .model
                        .delivery(&delivery)
                        .and_then(|d| self.stage.model.work(&d.work))
                        .map(|w| w.brief.clone())
                        .filter(|b| !b.is_empty());
                    let brief = if !brief.is_empty() {
                        brief
                    } else {
                        head.clone().unwrap_or_default()
                    };
                    if brief.is_empty() {
                        self.error = Some("Brief reference unavailable for this delivery.".into());
                        continue;
                    }
                    let current_brief = head.filter(|h| h != &brief);
                    let reason = if reason.trim().is_empty() {
                        if reject {
                            "Returned for changes from Stage".to_owned()
                        } else {
                            "Accepted from Stage".to_owned()
                        }
                    } else {
                        reason.trim().to_owned()
                    };
                    let fingerprint = format!(
                        "stage-accept:{}:{}:{}:{}:{}:{}",
                        self.operator.trim(),
                        delivery,
                        brief,
                        current_brief.as_deref().unwrap_or(""),
                        reject,
                        reason
                    );
                    let req_id = match self
                        .stage
                        .stable_request_id("stage-review", &fingerprint)
                    {
                        Ok(id) => id,
                        Err(e) => {
                            self.error = Some(e.to_string());
                            continue;
                        }
                    };
                    self.stage.pending_request_fingerprint = Some(fingerprint);
                    self.command_with_request(
                        ctx,
                        Command::Accept {
                            delivery,
                            brief,
                            current_brief,
                            reject,
                            reason,
                        },
                        Some(req_id),
                    );
                    self.notice = "Recording review…".into();
                }
                Action::RespondRequest {
                    request,
                    response,
                    note,
                } => {
                    let note = note.trim().to_owned();
                    let note_optional = matches!(
                        response,
                        ai_personas::neural::human_requests::Response::Take
                            | ai_personas::neural::human_requests::Response::Release
                    );
                    if note_optional || !note.is_empty() {
                        let operator = self.operator.trim();
                        let record = self
                            .records("human_requests")
                            .iter()
                            .find(|r| inbox::handle(r) == request);
                        let req_work = record
                            .and_then(|r| r["body"]["work"].as_str())
                            .or_else(|| {
                                self.stage
                                    .model
                                    .need(&request)
                                    .and_then(|n| n.work.as_deref())
                            })
                            .unwrap_or("");
                        let req_persona = record
                            .and_then(|r| r["body"]["requester"].as_str())
                            .or_else(|| {
                                self.stage
                                    .model
                                    .need(&request)
                                    .and_then(|n| n.persona.as_deref())
                            });
                        let start_after_reply = self
                            .paused_controls_for_target(req_work, req_persona)
                            .is_empty();
                        let fingerprint = format!(
                            "stage-human-respond:{}:{}:{:?}:{}",
                            operator, request, response, note
                        );
                        let req_id = match self
                            .stage
                            .stable_request_id("stage-human-respond", &fingerprint)
                        {
                            Ok(id) => id,
                            Err(e) => {
                                self.error = Some(e.to_string());
                                continue;
                            }
                        };
                        self.stage.pending_request_fingerprint = Some(fingerprint);
                        self.stage.pending_request_reply =
                            (!note.is_empty()).then(|| (request.clone(), note.clone()));
                        self.notice = match response {
                            ai_personas::neural::human_requests::Response::Take => {
                                "Taking request…".into()
                            }
                            ai_personas::neural::human_requests::Response::Release => {
                                "Releasing request…".into()
                            }
                            ai_personas::neural::human_requests::Response::Contribute => {
                                "Sending observation…".into()
                            }
                            ai_personas::neural::human_requests::Response::Update => {
                                "Sending progress…".into()
                            }
                            ai_personas::neural::human_requests::Response::Complete => {
                                "Reporting completion…".into()
                            }
                            ai_personas::neural::human_requests::Response::Unable => {
                                "Reporting unable…".into()
                            }
                        };
                        self.dispatch(
                            ctx,
                            Command::HumanRespond {
                                request,
                                response,
                                note,
                                files: Default::default(),
                                field_report: Default::default(),
                            },
                            Some(req_id),
                            start_after_reply,
                        );
                    }
                }
                Action::SetScope(scope) => {
                    if let Some(ref wid) = scope {
                        let keep_focus = match &self.focus {
                            Focus::None => true,
                            Focus::Persona(id) => {
                                persona_in_work_scope(&self.stage.model, id, wid)
                            }
                            other => other
                                .work(&self.stage.model)
                                .is_some_and(|fw| fw == wid.as_str()),
                        };
                        if !keep_focus {
                            self.focus = Focus::None;
                        }
                        self.select_activity(wid);
                    }
                    self.stage.scope_work = scope;
                    ctx.request_repaint();
                }
                Action::FilterDeliveriesReview => {
                    self.stage.canvas.delivery_filter = canvas::DeliveryFilter::Unreviewed;
                }
                Action::Find => {
                    self.stage.palette.open = false;
                    if !self.snapshot.hydration.events_complete {
                        self.prioritize_backfill(data::BackfillPriority::Events);
                    }
                    self.open_workspace_find(ctx);
                    ctx.request_repaint();
                }
                Action::Settings => {
                    self.stage.palette.open = false;
                    self.open_workspace_settings();
                    ctx.request_repaint();
                }
                Action::Library => self.open_library(ctx),
                Action::FileViewer => file_desk::request(ctx, false),
                Action::CommandBench => {
                    self.stage.palette.open = false;
                    self.command_bench.open = true;
                    ctx.request_repaint();
                }
                Action::OpenRelationships => {
                    self.stage.palette.open = false;
                    self.workspace_find.close();
                    self.command_bench.open = false;
                    self.open_tool(Tool::Profile);
                    self.profile_view = people::ProfileView::Connections;
                    ctx.request_repaint();
                }
                Action::OperatorDesk => {
                    self.stage.palette.open = false;
                    self.operator_desk.open();
                    ctx.request_repaint();
                }
                Action::ToggleTheme => {
                    self.layout.dark = !self.layout.dark;
                    theme::apply(ctx, self.layout.dark, self.layout.scale);
                    self.save_layout();
                    ctx.request_repaint();
                }
                Action::ToggleDrawer => {
                    self.stage.drawer_collapsed = !self.stage.drawer_collapsed;
                    ctx.request_repaint();
                }
                Action::Palette => {
                    self.stage.palette.toggle();
                    if self.stage.palette.open {
                        self.workspace_find.close();
                    }
                    ctx.request_repaint();
                }
                Action::ToggleMindStream => {
                    if self.stage.stream.size == stream::DockSize::Ticker {
                        self.stage.stream.set_size(stream::DockSize::Docked);
                        self.stage.stream.mode = stream::DockMode::LiveAndChanges;
                    } else if self.stage.stream.mode != stream::DockMode::LiveAndChanges {
                        self.stage.stream.mode = stream::DockMode::LiveAndChanges;
                        if self.stage.stream.size == stream::DockSize::Expanded {
                            self.stage.stream.set_size(stream::DockSize::Docked);
                        }
                    } else {
                        self.stage.stream.set_size(stream::DockSize::Ticker);
                    }
                    ctx.request_repaint();
                }
                Action::OpenMindStream => {
                    if self.stage.stream.size == stream::DockSize::Ticker {
                        self.stage.stream.set_size(stream::DockSize::Docked);
                    }
                    self.stage.stream.mode = stream::DockMode::LiveAndChanges;
                    ctx.request_repaint();
                }
                Action::OpenDockMode(mode) => {
                    if self.tool.is_some() {
                        self.close_tool_sheet(ctx);
                    }
                    if self.delivery_reader.is_open() {
                        self.delivery_reader.close();
                    }
                    self.stage.stream.mode = mode;
                    self.stage.stream.set_size(stream::DockSize::Docked);
                    ctx.request_repaint();
                }
                Action::ToggleDeltaStage => {
                    if self.tool.is_some() {
                        self.close_tool_sheet(ctx);
                    }
                    if self.delivery_reader.is_open() {
                        self.delivery_reader.close();
                    }
                    if self.stage.delta_view.expanded {
                        self.stage.delta_view.collapse();
                    } else {
                        if self.stage.delta_view.selected_rev_id.is_none() {
                            let latest = match self.stage.scope_work.as_deref() {
                                Some(wid) => self
                                    .delta_ledger
                                    .latest_for_work(wid, 1)
                                    .into_iter()
                                    .next(),
                                None => self.delta_ledger.revisions.last(),
                            };
                            if let Some(latest) = latest {
                                self.stage.delta_view.selected_rev_id = Some(latest.id);
                            }
                        }
                        self.stage.delta_view.expanded = true;
                    }
                    ctx.request_repaint();
                }
                Action::InspectFlowRelay { relay_id, expand } => {
                    if self.tool.is_some() {
                        self.close_tool_sheet(ctx);
                    }
                    if self.delivery_reader.is_open() {
                        self.delivery_reader.close();
                    }
                    self.stage.delta_view.collapse();
                    self.stage.stream.select_flow_relay(relay_id, expand);
                    ctx.request_repaint();
                }
                Action::ToggleFlowStage => {
                    if self.tool.is_some() {
                        self.close_tool_sheet(ctx);
                    }
                    if self.delivery_reader.is_open() {
                        self.delivery_reader.close();
                    }
                    self.stage.delta_view.collapse();
                    if self.stage.stream.mode == stream::DockMode::FlowAndOutputs
                        && self.stage.stream.size == stream::DockSize::Expanded
                    {
                        self.stage.stream.set_size(stream::DockSize::Docked);
                    } else {
                        self.stage.stream.mode = stream::DockMode::FlowAndOutputs;
                        self.stage.stream.set_size(stream::DockSize::Expanded);
                    }
                    ctx.request_repaint();
                }
                Action::OpenCommandReceipt(receipt) => {
                    let cmd = self.command_bench.locate(receipt);
                    self.command(ctx, cmd);
                    ctx.request_repaint();
                }
                Action::OpenRejection(seq) => {
                    self.open_rejection(ctx, seq);
                }
                Action::RequestFlowDetail(key) => {
                    let _ = self.flow_details.get_or_request(key, &self.flow_worker);
                }
                Action::LoadOlderFlow => {
                    self.flow_worker.load_older(80);
                }
            }
        }
    }

    pub(super) fn open_library(&mut self, ctx: &egui::Context) {
        if self.running {
            if let Err(error) = open_library_window_preserving_viewport(ctx, &self.operator) {
                self.error = Some(error.to_string());
            }
        } else if !self.busy {
            self.show_library = true;
        }
    }

    /// The floating frameless Studio deep-tool sheet. The Stage stays underneath.
    fn tool_sheet(&mut self, ctx: &egui::Context) {
        let Some(tool) = self.tool else {
            ctx.data_mut(|d| d.insert_temp(egui::Id::new("studio_tool_sheet_occluded"), false));
            if !self.stage.sheet_owned_sublayers.is_empty() {
                ctx.memory(|m| {
                    let visible = m.areas().visible_layer_ids();
                    self.stage.sheet_owned_sublayers.retain(|l| visible.contains(l));
                });
            }
            return;
        };
        if self.delivery_reader.is_open() {
            self.delivery_reader.close();
        }
        if tool == Tool::Delivery
            && (self.layout.delivery.is_empty()
                || self.stage.model.delivery(&self.layout.delivery).is_none())
        {
            self.ensure_delivery_selection();
        }
        let sheet_id_str = tool_sheet_id(tool);
        if self.stage.last_sheet_tool != Some(tool) {
            if self
                .stage
                .last_sheet_tool
                .is_some_and(|prev| tool_sheet_id(prev) != sheet_id_str)
            {
                self.stage.sheet_restore_rect = None;
                self.stage.sheet_restore_pending = false;
            }
            if tool == Tool::Artifacts {
                self.stage.artifacts_sidebar_init = false;
            }
            self.stage.last_sheet_tool = Some(tool);
        }

        let mut open = true;
        let dark = self.layout.dark;
        let p = theme::Palette::new(dark);
        let screen = ctx.content_rect();
        // Anchor the backdrop scrim and floating sheet strictly below the top navigation bar
        // (and any alert strip) so clicking top-nav tabs (Work / Characters / Files / Settings / …)
        // is never intercepted by the overlay scrim.
        let top_y = self
            .stage
            .top_chrome_bottom
            .max(screen.top() + 44.0_f32)
            .min(screen.bottom() - 1.0_f32);
        let sheet_viewport = egui::Rect::from_min_max(
            egui::pos2(screen.left(), top_y),
            screen.max,
        );
        let bounds = sheet_viewport.shrink(8.0_f32);
        let maximized = self.stage.sheet_maximized;
        let dismissable = self.can_dismiss_tool_sheet(ctx);
        let scrim_id = egui::Id::new(TOOL_SCRIM_ID);
        let sheet_id = egui::Id::new(sheet_id_str);
        let scrim_layer = egui::LayerId::new(egui::Order::Middle, scrim_id);
        let sheet_layer = egui::LayerId::new(egui::Order::Foreground, sheet_id);
        let reader_scrim_layer =
            egui::LayerId::new(egui::Order::Middle, egui::Id::new(DELIVERY_READER_SCRIM_ID));
        let reader_sheet_layer =
            egui::LayerId::new(egui::Order::Foreground, egui::Id::new(DELIVERY_READER_SHEET_ID));
        // Detect any open top-level or child modal (including `file_history`, `activity_sources`,
        // `message_receipt`, `packet_changes`, `encounter`, `requested_activities`, `mesh_profile`,
        // `package_reviews`, `asset_feedback`, `library_search`, `question_history`,
        // `character_paths`, `operator_desk`, and `delivery_desk.{compare,cam,origins}`) via
        // explicit state flags plus dynamic `areas.visible_layer_ids()`, while excluding active
        // egui popups owned by the sheet and any previous-frame Delivery Reader handoff layers.
        let (top_modal_open, candidate_modal_layers) = ctx.memory(|m| {
            let areas = m.areas();
            let layers: Vec<egui::LayerId> = areas
                .visible_layer_ids()
                .into_iter()
                .filter(|&layer| {
                    matches!(layer.order, egui::Order::Middle | egui::Order::Foreground)
                        && layer != scrim_layer
                        && layer != sheet_layer
                        && !is_tool_sheet_layer(layer)
                        && !self.stage.sheet_owned_sublayers.contains(&layer)
                        && areas.parent_layer(layer) != Some(sheet_layer)
                        && layer != reader_scrim_layer
                        && layer != reader_sheet_layer
                        && !self.stage.reader_owned_sublayers.contains(&layer)
                        && areas.parent_layer(layer) != Some(reader_sheet_layer)
                })
                .collect();
            (m.top_modal_layer().is_some(), layers)
        });
        let child_modal_layer_open = candidate_modal_layers
            .into_iter()
            .any(|layer| !egui::Popup::is_id_open(ctx, layer.id));
        let higher_modal_open = self.stage.palette.open
            || self.dialog.is_some()
            || self.workspace_find.open
            || self.file_history.is_open()
            || self.command_bench.open
            || self.print_preview.is_some()
            || self.export_dialog.is_some()
            || self.intake.is_some()
            || self.finding_notice.is_some()
            || self.role_receipts.is_some()
            || self.rejection.is_some()
            || self.requested_activities.is_open()
            || top_modal_open
            || child_modal_layer_open;
        let scrim_color = p.backdrop_scrim();
        let scrim_clicked = egui::Area::new(scrim_id)
            .order(egui::Order::Middle)
            .fixed_pos(sheet_viewport.min)
            .default_size(sheet_viewport.size())
            .interactable(!higher_modal_open)
            .movable(false)
            .constrain(false)
            .fade_in(false)
            .show(ctx, |ui| {
                ui.set_min_size(sheet_viewport.size());
                ui.set_max_size(sheet_viewport.size());
                let (_rect, resp) =
                    ui.allocate_exact_size(sheet_viewport.size(), egui::Sense::click_and_drag());
                ui.painter().rect_filled(sheet_viewport, 0.0_f32, scrim_color);
                resp.clicked()
            })
            .inner;

        let corner_r: u8 = if maximized { 6 } else { 10 };
        let sheet_frame = egui::Frame::new()
            .fill(p.canvas)
            .stroke(Stroke::new(1.0_f32, p.hairline))
            .corner_radius(egui::CornerRadius::same(corner_r))
            .shadow(p.elevated_shadow())
            .inner_margin(egui::Margin::ZERO);
        let frame_chrome = sheet_frame.total_margin().sum() + egui::vec2(2.0_f32, 2.0_f32);
        let max_size = (bounds.size() - frame_chrome).max(egui::vec2(1.0_f32, 1.0_f32));
        let is_canvas_tool = matches!(tool, Tool::Artifacts | Tool::Delivery);
        let is_persona_tool = matches!(tool, Tool::Profile | Tool::Character | Tool::Atlas);
        // Slim 38px header & edge-to-edge canvas for Artifacts/Delivery; 44px editorial header otherwise.
        let header_h = if is_canvas_tool { 38.0_f32 } else { 44.0_f32 };
        let header_margin = if is_canvas_tool {
            egui::Margin::symmetric(14, 5)
        } else {
            egui::Margin::symmetric(16, 7)
        };
        let header_btn_sz = if is_canvas_tool { 24.0_f32 } else { 26.0_f32 };
        let body_margin = if is_canvas_tool {
            egui::Margin::ZERO
        } else {
            egui::Margin::symmetric(14, 10)
        };
        let header_and_body_chrome_h =
            header_h + f32::from(body_margin.top) + f32::from(body_margin.bottom);
        let min_size = egui::vec2(
            640.0_f32.min(max_size.x),
            (400.0_f32 + header_and_body_chrome_h).min(max_size.y),
        );
        let default_size = if is_canvas_tool {
            egui::vec2(
                (bounds.width() * 0.92_f32).clamp(min_size.x, max_size.x),
                (bounds.height() * 0.92_f32).clamp(min_size.y, max_size.y),
            )
        } else if is_persona_tool {
            egui::vec2(
                (bounds.width() * 0.945_f32)
                    .min(1360.0_f32)
                    .clamp(min_size.x, max_size.x),
                (bounds.height() * 0.96_f32).clamp(min_size.y, max_size.y),
            )
        } else if tool == Tool::Usage {
            egui::vec2(
                (bounds.width() * 0.88_f32)
                    .min(1280.0_f32)
                    .clamp(min_size.x, max_size.x),
                (bounds.height() * 0.88_f32).clamp(min_size.y, max_size.y),
            )
        } else {
            egui::vec2(
                (bounds.width() * 0.74_f32).min(1200.0_f32).clamp(min_size.x, max_size.x),
                (bounds.height() * 0.92_f32).clamp(min_size.y, max_size.y),
            )
        };
        let default_pos = bounds.center() - default_size * 0.5_f32;

        let (sheet_title, sheet_subtitle, sheet_accent) = self.tool_sheet_identity(tool, p);
        let a11y_title = match &sheet_subtitle {
            Some(sub) => format!("{sheet_title} · {sub}"),
            None => sheet_title.to_owned(),
        };

        let restoring = !maximized && self.stage.sheet_restore_pending;
        let mut win = egui::Window::new(a11y_title)
            .id(sheet_id)
            .order(egui::Order::Foreground)
            .fade_in(false)
            .title_bar(false)
            .collapsible(false)
            .constrain_to(bounds)
            .frame(sheet_frame);
        win = if maximized {
            win.resizable(false)
                .movable(false)
                .fixed_pos(bounds.min)
                .fixed_size(max_size)
        } else if restoring {
            let restore_rect = self.stage.sheet_restore_rect;
            let target_size = restore_rect
                .map(|r| (r.size() - frame_chrome).clamp(min_size, max_size))
                .unwrap_or(default_size);
            let target_pos = restore_rect
                .map(|r| {
                    egui::pos2(
                        r.min.x.clamp(bounds.left(), (bounds.right() - target_size.x).max(bounds.left())),
                        r.min.y.clamp(bounds.top(), (bounds.bottom() - target_size.y).max(bounds.top())),
                    )
                })
                .unwrap_or(default_pos);
            win.movable(true)
                .current_pos(target_pos)
                .fixed_size(target_size)
        } else {
            win.resizable(true)
                .movable(true)
                .min_size(min_size)
                .max_size(max_size)
                .default_size(default_size)
                .default_pos(default_pos)
        };
        if higher_modal_open {
            win = win.interactable(false);
        }
        ctx.data_mut(|d| {
            d.insert_temp(
                egui::Id::new("studio_tool_sheet_occluded"),
                higher_modal_open,
            );
        });

        let mut toggle_maximize = false;
        let win_resp = win.show(ctx, |ui| {
            let target_min = if maximized { max_size } else { min_size };
            ui.set_min_size(target_min);
            let mut active = tool;

            // Custom Studio sheet header bar pinned strictly to the top of the sheet.
            let mut switch_to: Option<Tool> = None;
            let header_resp =
                egui::TopBottomPanel::top(egui::Id::new(("stage-tool-sheet-header", sheet_id_str)))
                .exact_height(header_h)
                .show_separator_line(false)
                .frame(
                    egui::Frame::new()
                        .fill(p.header)
                        .corner_radius(egui::CornerRadius {
                            nw: corner_r,
                            ne: corner_r,
                            sw: 0,
                            se: 0,
                        })
                        .inner_margin(header_margin),
                )
                .show_inside(ui, |ui| {
                    let sheet_w = ui.available_width();
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        if paint_close_icon_button(ui, header_btn_sz, "Close (Esc)", p) {
                            open = false;
                        }
                        if sheet_maximize_button(ui, maximized, header_btn_sz, p) {
                            toggle_maximize = true;
                        }
                        let esc_label = if sheet_w >= 720.0_f32 {
                            "Esc · return to Stage"
                        } else {
                            "Esc"
                        };
                        let esc_pill = egui::Button::new(
                            design::mono_bold(esc_label, 10.0_f32).color(p.muted),
                        )
                        .fill(p.field)
                        .stroke(Stroke::new(0.75_f32, p.border))
                        .corner_radius(10)
                        .min_size(egui::vec2(
                            0.0_f32,
                            if is_canvas_tool { 20.0_f32 } else { 22.0_f32 },
                        ))
                        .wrap_mode(egui::TextWrapMode::Extend);
                        if ui
                            .add(esc_pill)
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text("Close sheet and return to the Stage (Esc)")
                            .clicked()
                        {
                            open = false;
                        }

                        // Left side: active return breadcrumb pills (0px when inactive) + anchored family tabs (zero horizontal jitter) or title + subtitle.
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            let prev_x = ui.spacing().item_spacing.x;
                            ui.spacing_mut().item_spacing.x = 0.0_f32;
                            let mut any_return = false;
                            any_return |=
                                paint_return_pill(ui, p, dark, |ui| self.file_history_return(ui));
                            any_return |=
                                paint_return_pill(ui, p, dark, |ui| self.board_return(ui));
                            any_return |=
                                paint_return_pill(ui, p, dark, |ui| self.rejection_return(ui));
                            ui.spacing_mut().item_spacing.x = prev_x;
                            if any_return {
                                top_bar_divider(ui, p);
                            }
                            ui.spacing_mut().item_spacing.x = 7.0_f32;

                            let (dot_r, _) = ui.allocate_exact_size(
                                egui::vec2(6.5_f32, 6.5_f32),
                                egui::Sense::hover(),
                            );
                            ui.painter().circle_filled(
                                dot_r.center(),
                                3.0_f32,
                                p.ink_on(sheet_accent, p.header),
                            );

                            if let Some((items, tone)) = self.tool_sheet_family(active, p) {
                                // Anchor family tabs at a fixed left position so switching Profile /
                                // Character Lab / Character Atlas (or Work tabs) never shifts tabs horizontally.
                                ui.spacing_mut().item_spacing.x = 4.0_f32;
                                for &(target, label) in items {
                                    let is_active = target == active;
                                    if paint_sheet_family_tab(ui, label, is_active, tone, p, dark)
                                        && !is_active
                                    {
                                        switch_to = Some(target);
                                    }
                                }
                                if let Some(sub) = sheet_subtitle.as_deref() {
                                    if ui.available_width() > 56.0_f32 {
                                        ui.spacing_mut().item_spacing.x = 7.0_f32;
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new("·")
                                                    .size(12.0_f32)
                                                    .color(p.muted),
                                            )
                                            .selectable(false),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                design::medium(sub, 12.0_f32).color(p.muted),
                                            )
                                            .truncate()
                                            .selectable(false),
                                        )
                                        .on_hover_text(sub);
                                    }
                                }
                            } else {
                                ui.add(
                                    egui::Label::new(
                                        design::semibold(sheet_title, 14.0_f32).color(p.text),
                                    )
                                    .wrap_mode(egui::TextWrapMode::Extend)
                                    .selectable(false),
                                );
                                if let Some(sub) = sheet_subtitle.as_deref() {
                                    if ui.available_width() > 48.0_f32 {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new("·")
                                                    .size(12.0_f32)
                                                    .color(p.muted),
                                            )
                                            .selectable(false),
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                design::medium(sub, 12.0_f32).color(p.muted),
                                            )
                                            .truncate()
                                            .selectable(false),
                                        )
                                        .on_hover_text(sub);
                                    }
                                }
                            }
                        });
                    });
                });
            let hr = header_resp.response.rect;
            design::specimen_card_chrome(
                ui.painter(),
                hr,
                f32::from(corner_r),
                Some(sheet_accent),
                p,
                dark,
            );
            ui.painter().line_segment(
                [
                    egui::pos2(hr.left(), hr.bottom() - 0.5_f32),
                    egui::pos2(hr.right(), hr.bottom() - 0.5_f32),
                ],
                Stroke::new(1.0_f32, p.border),
            );

            if let Some(next) = switch_to {
                self.switch_sheet_tool(next);
                active = next;
            }

            // Sheet body fills the full remaining height directly below the header bar.
            let body_rect = ui.available_rect_before_wrap();
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::new()
                        .fill(Color32::TRANSPARENT)
                        .inner_margin(body_margin),
                )
                .show_inside(ui, |ui| match active {
                    Tool::Activity => self.studio(ui),
                    Tool::Delivery => self.home_package_page(ui),
                    Tool::Profile => self.people(ui),
                    Tool::Inbox => self.human_inbox(ui),
                    Tool::Responsibilities => self.responsibility_board(ui),
                    Tool::Agreements => self.agreements(ui),
                    Tool::Artifacts => self.artifacts(ui),
                    Tool::Character => self.character(ui),
                    Tool::Atlas => self.character_atlas(ui),
                    Tool::Usage => {
                        let (tracker_actions, show_audit) =
                            crate::desktop::llm_tracker::ui::show_console(
                                ui,
                                &mut self.llm_tracker,
                                true,
                                true,
                            );
                        if show_audit {
                            self.usage_panel(ui);
                        }
                        for act in tracker_actions {
                            match act {
                                crate::desktop::llm_tracker::TrackerAction::OpenConnectionSettings => {
                                    self.open_workspace_settings();
                                }
                                crate::desktop::llm_tracker::TrackerAction::OpenWorkspace(dir) => {
                                    self.switch_workspace = Some(dir);
                                }
                            }
                        }
                    }
                });
            ui.expand_to_include_rect(body_rect);
        });
        self.stage.sheet_owned_sublayers =
            ctx.memory(|m| m.areas().child_layers(sheet_layer).collect());
        ctx.data_mut(|d| d.insert_temp(egui::Id::new("studio_tool_sheet_occluded"), false));

        let sheet_rect = win_resp.as_ref().map(|r| r.response.rect);
        if restoring {
            self.stage.sheet_restore_pending = false;
            ctx.request_repaint();
        } else if !maximized {
            if let Some(rect) = sheet_rect {
                self.stage.sheet_restore_rect = Some(rect);
            }
        }
        if toggle_maximize {
            self.stage.sheet_maximized = !self.stage.sheet_maximized;
            if !self.stage.sheet_maximized {
                self.stage.sheet_restore_pending = true;
            }
            ctx.request_repaint();
        }
        let scrim_outside_sheet = sheet_rect.is_none_or(|rect| {
            ctx.input(|i| i.pointer.interact_pos().or_else(|| i.pointer.latest_pos()))
                .is_none_or(|pos| !rect.contains(pos))
        });
        if scrim_clicked && dismissable && scrim_outside_sheet {
            open = false;
        }
        if !open {
            self.close_tool_sheet(ctx);
        } else if self.tool != Some(Tool::Delivery) {
            self.delivery_desk.close_overlay();
        }
    }

    /// Floating 1-Click Delivery Reader overlay anchored strictly below the top bar.
    fn delivery_reader_sheet(&mut self, ctx: &egui::Context) {
        if !self.delivery_reader.is_open() || self.tool.is_some() {
            if self.tool.is_some() && self.delivery_reader.is_open() {
                self.delivery_reader.close();
            }
            if !self.stage.reader_owned_sublayers.is_empty() {
                ctx.memory(|m| {
                    let visible = m.areas().visible_layer_ids();
                    self.stage
                        .reader_owned_sublayers
                        .retain(|l| visible.contains(l));
                });
            }
            return;
        }
        let Some(active_ref) = self
            .delivery_reader
            .active_delivery_ref()
            .map(str::to_owned)
        else {
            self.delivery_reader.close();
            return;
        };
        let model = self.stage.model.clone();
        let Some(delivery) = model
            .deliveries
            .iter()
            .find(|d| d.reference == active_ref)
        else {
            self.delivery_reader.close();
            return;
        };

        let dark = self.layout.dark;
        let p = theme::Palette::new(dark);
        let scope_work = self.stage.scope_work.as_deref();
        let mut deliveries_list: Vec<&model::DeliveryNode> = model
            .deliveries
            .iter()
            .filter(|d| scope_work.is_none_or(|sw| d.work == sw))
            .collect();
        if !deliveries_list.iter().any(|d| d.reference == delivery.reference) {
            deliveries_list = model.deliveries.iter().collect();
        }
        let owner_name = if delivery.owner.is_empty() {
            ""
        } else {
            model.label(&delivery.owner)
        };
        let owner_color = if delivery.owner.is_empty() {
            p.muted
        } else {
            model
                .persona(&delivery.owner)
                .map(|person| person.color)
                .unwrap_or_else(|| persona_color(&delivery.owner))
        };

        let screen = ctx.content_rect();
        let top_y = self
            .stage
            .top_chrome_bottom
            .max(screen.top() + 44.0_f32)
            .min(screen.bottom() - 1.0_f32);
        let sheet_viewport = egui::Rect::from_min_max(
            egui::pos2(screen.left(), top_y),
            screen.max,
        );
        let bounds = sheet_viewport.shrink(10.0_f32);
        let avail_w = sheet_viewport.width().max(320.0_f32);
        let avail_h = sheet_viewport.height().max(260.0_f32);
        let sheet_w = (avail_w * 0.88_f32)
            .min(1180.0_f32)
            .min(bounds.width().max(1.0_f32))
            .max(320.0_f32.min(bounds.width().max(1.0_f32)));
        let sheet_h = (avail_h * 0.90_f32)
            .min(bounds.height().max(1.0_f32))
            .max(260.0_f32.min(bounds.height().max(1.0_f32)));
        let sheet_size = egui::vec2(sheet_w, sheet_h);
        let sheet_pos = egui::pos2(
            bounds.center().x - sheet_size.x * 0.5_f32,
            bounds.center().y - sheet_size.y * 0.5_f32,
        );

        let dismissable = self.can_dismiss_tool_sheet(ctx);
        let scrim_id = egui::Id::new(DELIVERY_READER_SCRIM_ID);
        let sheet_id = egui::Id::new(DELIVERY_READER_SHEET_ID);
        let scrim_layer = egui::LayerId::new(egui::Order::Middle, scrim_id);
        let sheet_layer = egui::LayerId::new(egui::Order::Foreground, sheet_id);
        let tool_scrim_layer = egui::LayerId::new(egui::Order::Middle, egui::Id::new(TOOL_SCRIM_ID));
        let (top_modal_open, candidate_modal_layers) = ctx.memory(|m| {
            let areas = m.areas();
            let layers: Vec<egui::LayerId> = areas
                .visible_layer_ids()
                .into_iter()
                .filter(|&layer| {
                    matches!(layer.order, egui::Order::Middle | egui::Order::Foreground)
                        && layer != scrim_layer
                        && layer != sheet_layer
                        && !self.stage.reader_owned_sublayers.contains(&layer)
                        && areas.parent_layer(layer) != Some(sheet_layer)
                        && layer != tool_scrim_layer
                        && !is_tool_sheet_layer(layer)
                        && !self.stage.sheet_owned_sublayers.contains(&layer)
                        && areas
                            .parent_layer(layer)
                            .is_none_or(|parent| !is_tool_sheet_layer(parent))
                })
                .collect();
            (m.top_modal_layer().is_some(), layers)
        });
        let child_modal_layer_open = candidate_modal_layers
            .into_iter()
            .any(|layer| !egui::Popup::is_id_open(ctx, layer.id));
        let higher_modal_open = self.stage.palette.open
            || self.dialog.is_some()
            || self.workspace_find.open
            || self.file_history.is_open()
            || self.command_bench.open
            || self.print_preview.is_some()
            || self.export_dialog.is_some()
            || self.intake.is_some()
            || self.finding_notice.is_some()
            || self.role_receipts.is_some()
            || self.rejection.is_some()
            || self.requested_activities.is_open()
            || top_modal_open
            || child_modal_layer_open;

        let scrim_color = p.backdrop_scrim();
        let scrim_clicked = egui::Area::new(scrim_id)
            .order(egui::Order::Middle)
            .fixed_pos(sheet_viewport.min)
            .default_size(sheet_viewport.size())
            .interactable(!higher_modal_open)
            .movable(false)
            .constrain(false)
            .fade_in(false)
            .show(ctx, |ui| {
                ui.set_min_size(sheet_viewport.size());
                ui.set_max_size(sheet_viewport.size());
                let (_rect, resp) = ui.allocate_exact_size(
                    sheet_viewport.size(),
                    egui::Sense::click_and_drag(),
                );
                ui.painter().rect_filled(sheet_viewport, 0.0_f32, scrim_color);
                resp.clicked()
            })
            .inner;

        let mut win = egui::Window::new(format!("Delivery Reader · {}", delivery.title))
            .id(sheet_id)
            .order(egui::Order::Foreground)
            .fade_in(false)
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .movable(false)
            .fixed_pos(sheet_pos)
            .fixed_size(sheet_size)
            .constrain_to(bounds)
            .frame(
                egui::Frame::NONE
                    .corner_radius(egui::CornerRadius::same(8))
                    .shadow(p.elevated_shadow()),
            );
        if higher_modal_open {
            win = win.interactable(false);
        }

        let win_resp = win.show(ctx, |ui| {
            ui.set_min_size(sheet_size);
            ui.set_max_size(sheet_size);
            self.delivery_reader.show(
                ctx,
                ui,
                delivery,
                &deliveries_list,
                owner_name,
                owner_color,
                dark,
            )
        });
        self.stage.reader_owned_sublayers =
            ctx.memory(|m| m.areas().child_layers(sheet_layer).collect());

        let sheet_rect = win_resp.as_ref().map(|r| r.response.rect);
        let scrim_outside_sheet = sheet_rect.is_none_or(|rect| {
            ctx.input(|i| i.pointer.interact_pos().or_else(|| i.pointer.latest_pos()))
                .is_none_or(|pos| !rect.contains(pos))
        });
        let reader_action = win_resp
            .and_then(|r| r.inner)
            .unwrap_or(delivery_reader::DeliveryReaderAction::None);

        use delivery_reader::DeliveryReaderAction;
        match reader_action {
            DeliveryReaderAction::None => {
                if scrim_clicked
                    && dismissable
                    && !higher_modal_open
                    && scrim_outside_sheet
                    && !self.delivery_reader.opened_this_frame(ctx)
                {
                    self.delivery_reader.close();
                    ctx.request_repaint();
                }
            }
            DeliveryReaderAction::Close => {
                self.delivery_reader.close();
                ctx.request_repaint();
            }
            DeliveryReaderAction::StepDelivery(next_ref) => {
                self.open_delivery_reader(ctx, &next_ref, None);
            }
            DeliveryReaderAction::OpenDeliveryDesk(deliv_ref, opt_art) => {
                self.delivery_reader.close();
                let work = model
                    .delivery(&deliv_ref)
                    .map(|d| d.work.clone())
                    .unwrap_or_default();
                if let Some(art_ref) = opt_art {
                    if !work.is_empty() {
                        self.return_to_issued_file(&delivery_desk::ReturnTo {
                            package: deliv_ref,
                            work,
                            file: art_ref,
                        });
                    } else {
                        self.open_issued_package(ctx, &deliv_ref);
                    }
                } else if !work.is_empty() {
                    self.open_home_delivery(&deliv_ref, &work);
                } else {
                    self.open_issued_package(ctx, &deliv_ref);
                }
                ctx.request_repaint();
            }
            DeliveryReaderAction::OpenArtifactFull(deliv_ref, art_ref) => {
                self.delivery_reader.close();
                let art_name = model
                    .delivery(&deliv_ref)
                    .and_then(|d| d.artifacts.iter().find(|a| a.reference == art_ref))
                    .map(|a| {
                        if !a.path.is_empty() {
                            a.path.clone()
                        } else {
                            a.name.clone()
                        }
                    })
                    .unwrap_or_default();
                self.open_named_resource(ctx, art_ref, Some((deliv_ref, art_name)));
                ctx.request_repaint();
            }
            DeliveryReaderAction::AcceptDelivery(deliv_ref) => {
                if self.busy {
                    self.notice =
                        "Studio is finishing an action — please click Accept again once idle."
                            .into();
                    ctx.request_repaint();
                } else {
                    let (brief, brief_amended) = delivery_review_brief(&model, &deliv_ref);
                    if brief_amended {
                        self.delivery_reader.close();
                        let work = model
                            .delivery(&deliv_ref)
                            .map(|d| d.work.clone())
                            .unwrap_or_default();
                        if !work.is_empty() {
                            self.open_home_delivery(&deliv_ref, &work);
                        } else {
                            self.open_issued_package(ctx, &deliv_ref);
                        }
                        self.notice = "The work brief was amended after this edition was issued. Confirm brief terms in Delivery desk before accepting.".into();
                    } else {
                        let mut review_actions = Actions::default();
                        review_actions.push(Action::ReviewDelivery {
                            delivery: deliv_ref,
                            brief,
                            reject: false,
                            reason: "Accepted from Delivery Reader".to_owned(),
                        });
                        self.apply_stage_actions(ctx, review_actions);
                    }
                    ctx.request_repaint();
                }
            }
            DeliveryReaderAction::ReturnDelivery { reference, note } => {
                let trimmed_note = note.trim().to_owned();
                if self.busy {
                    if !trimmed_note.is_empty() {
                        ctx.copy_text(trimmed_note.clone());
                        self.notice = format!(
                            "Studio is finishing an action — please retry Return once idle (note copied to clipboard: \"{}\").",
                            model::clip(&trimmed_note, 120)
                        );
                    } else {
                        self.notice =
                            "Studio is finishing an action — please click Return again once idle."
                                .into();
                    }
                    ctx.request_repaint();
                } else {
                    let (brief, brief_amended) = delivery_review_brief(&model, &reference);
                    if brief_amended {
                        self.delivery_reader.close();
                        let work = model
                            .delivery(&reference)
                            .map(|d| d.work.clone())
                            .unwrap_or_default();
                        if !work.is_empty() {
                            self.open_home_delivery(&reference, &work);
                        } else {
                            self.open_issued_package(ctx, &reference);
                        }
                        if !trimmed_note.is_empty() {
                            ctx.copy_text(trimmed_note.clone());
                            self.notice = format!(
                                "The work brief was amended after this edition was issued. Confirm brief terms in Delivery desk before returning (note copied to clipboard: \"{}\").",
                                model::clip(&trimmed_note, 120)
                            );
                        } else {
                            self.notice = "The work brief was amended after this edition was issued. Confirm brief terms in Delivery desk before returning.".into();
                        }
                    } else {
                        let mut review_actions = Actions::default();
                        review_actions.push(Action::ReviewDelivery {
                            delivery: reference,
                            brief,
                            reject: true,
                            reason: trimmed_note,
                        });
                        self.apply_stage_actions(ctx, review_actions);
                    }
                    ctx.request_repaint();
                }
            }
        }
    }

    fn tool_sheet_identity(
        &self,
        tool: Tool,
        p: theme::Palette,
    ) -> (&'static str, Option<String>, Color32) {
        let clipped_work = || {
            (!self.work.is_empty()).then(|| model::clip(self.stage.model.work_title(&self.work), 48))
        };
        match tool {
            Tool::Activity | Tool::Responsibilities | Tool::Agreements => {
                (tool.title(), clipped_work(), p.accent)
            }
            Tool::Delivery => {
                let sub = self
                    .stage
                    .model
                    .delivery(&self.layout.delivery)
                    .map(|d| d.title.trim())
                    .filter(|t| !t.is_empty())
                    .map(|name| model::clip(name, 52));
                (tool.title(), sub, p.teal)
            }
            Tool::Profile | Tool::Character => {
                let hue = if !self.persona.is_empty() {
                    persona_color(&self.persona)
                } else {
                    p.teal
                };
                let sub = (!self.persona.is_empty())
                    .then(|| model::clip(self.label(&self.persona), 36));
                (tool.title(), sub, hue)
            }
            Tool::Atlas => {
                let total = self.stage.model.personas.len();
                let ws_name = humanize_workspace_name(&workspace_name(&self.root));
                let sub = if total > 0 {
                    Some(format!(
                        "{total} {} · {ws_name}",
                        if total == 1 { "persona" } else { "personas" }
                    ))
                } else {
                    Some(ws_name)
                };
                (tool.title(), sub, p.teal)
            }
            Tool::Inbox => {
                if self.inbox.showing("") {
                    ("Needs you", Some("All workspace items".to_owned()), p.amber)
                } else {
                    ("Request", clipped_work(), p.amber)
                }
            }
            Tool::Usage => {
                use crate::desktop::llm_tracker::{store::TrackerScope, TrackerTab};
                let scope_sub = match &self.llm_tracker.scope {
                    TrackerScope::Global => "All workspaces (Global)".to_owned(),
                    TrackerScope::Workspace(dir) => {
                        let name = humanize_workspace_name(&workspace_name(dir));
                        format!("Workspace · {name}")
                    }
                    TrackerScope::Task { work_id, .. } => {
                        format!(
                            "Work · {}",
                            model::clip(self.stage.model.work_title(work_id), 40)
                        )
                    }
                };
                let sub = if self.llm_tracker.tab == TrackerTab::Audit {
                    format!("Workspace receipt storage · {scope_sub}")
                } else {
                    scope_sub
                };
                (tool.title(), Some(sub), p.accent)
            }
            Tool::Artifacts => {
                let sub = if !self.selected_reference.is_empty() {
                    let rev_suffix = self
                        .selected_reference
                        .rsplit_once('@')
                        .and_then(|(_, r)| r.parse::<u64>().ok())
                        .map(|r| format!(" · v{r}"))
                        .unwrap_or_default();
                    let rel_path = self
                        .viewer
                        .viewed_member()
                        .map(|m| m.name().to_owned())
                        .or_else(|| {
                            let meta_path = s(&self.preview_metadata, "path").trim();
                            (!meta_path.is_empty()).then(|| {
                                meta_path
                                    .trim_start_matches("./")
                                    .trim_start_matches('/')
                                    .to_owned()
                            })
                        })
                        .or_else(|| {
                            self.snapshot
                                .assets
                                .iter()
                                .find(|a| a["reference"] == self.selected_reference)
                                .map(|a| s(&a["body"], "path").trim())
                                .filter(|path| !path.is_empty())
                                .map(|path| {
                                    path.trim_start_matches("./")
                                        .trim_start_matches('/')
                                        .to_owned()
                                })
                        })
                        .or_else(|| self.viewer.current_source_name())
                        .unwrap_or_else(|| self.selected_reference.clone());
                    let display = format!("{}{rev_suffix}", model::clip(&rel_path, 48));
                    Some(display)
                } else if self.asset_work.is_empty() {
                    let work_count = self.stage.model.works.len();
                    Some(format!("All works ({work_count}) · Studio Archive"))
                } else {
                    Some(model::clip(self.stage.model.work_title(&self.asset_work), 48))
                };
                ("Files", sub, p.teal)
            }
        }
    }

    fn tool_sheet_family(
        &self,
        current: Tool,
        p: theme::Palette,
    ) -> Option<(&'static [(Tool, &'static str)], Color32)> {
        match current {
            Tool::Activity | Tool::Responsibilities | Tool::Agreements => Some((
                &[
                    (Tool::Activity, "Activity"),
                    (Tool::Responsibilities, "Responsibilities"),
                    (Tool::Agreements, "Agreements"),
                ],
                p.accent,
            )),
            Tool::Profile | Tool::Character | Tool::Atlas => {
                let hue = if !self.persona.is_empty() {
                    persona_color(&self.persona)
                } else {
                    p.teal
                };
                Some((
                    &[
                        (Tool::Profile, "Profile"),
                        (Tool::Character, "Character Lab"),
                        (Tool::Atlas, "Character Atlas"),
                    ],
                    hue,
                ))
            }
            _ => None,
        }
    }

    fn responsibility_board(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let cursor = self.home_index.latest_event(&self.work).unwrap_or(0);
        match self.responsibilities.show(ui, &self.root, &self.work, cursor, self.operator.trim(), self.busy) {
            Some(responsibilities::Action::SetRole(draft)) => self.save_role_draft(&ctx, draft),
            Some(responsibilities::Action::BriefSource(link)) => self.open_board_brief_source(&ctx, link),
            Some(responsibilities::Action::ChangeActivity { reopen, brief }) => {
                self.dialog = Some(Dialog::ActivityState { work: self.work.clone(), expected: brief, reopen, reason: String::new() })
            }
            Some(responsibilities::Action::Inspect(reference)) => self.open_board_source(&ctx, reference),
            Some(responsibilities::Action::OpenRequest(id)) => self.open_board_request(id),
            Some(responsibilities::Action::SaveOutside { reference, source, title }) => {
                self.export_closure_files(reference, source, &title)
            }
            Some(responsibilities::Action::RoleReceipts(r)) => self.open_role_receipts(&ctx, r),
            Some(responsibilities::Action::Message { person, text }) => {
                self.dialog = Some(Dialog::Participation {
                    work: self.work.clone(),
                    title: self.task_title().into(),
                    action: dialogs::Action::Message,
                    person,
                    text,
                    reply_to: None,
                    sources: Default::default(),
                })
            }
            Some(responsibilities::Action::Invite(person)) => {
                self.dialog = Some(Dialog::Participation {
                    work: self.work.clone(),
                    title: self.task_title().into(),
                    action: dialogs::Action::Invite,
                    person,
                    text: String::new(),
                    reply_to: None,
                    sources: Default::default(),
                })
            }
            None => {}
        }
    }

    fn usage_panel(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let activities: Vec<(String, String)> =
            self.home_index.activities.iter().map(|a| (a.id.clone(), a.title.clone())).collect();
        let generation = self.stage.model.records_generation;
        let cache_hit = self.stage.usage_sigils_generation == generation
            && self.stage.usage_sigils_work.as_deref() == Some(self.work.as_str());
        if !cache_hit {
            let wf = (!self.work.is_empty()).then_some(self.work.as_str());
            self.stage.usage_sigils = if !self.stage.model.personas.is_empty() {
                self.stage
                    .model
                    .personas
                    .iter()
                    .map(|p| {
                        let spec = if wf.is_none() || p.work.as_deref() == wf {
                            p.sigil
                        } else {
                            self.persona_sigil_spec(&p.id, wf)
                        };
                        (p.id.clone(), spec)
                    })
                    .collect()
            } else {
                self.records("personas")
                    .iter()
                    .filter_map(|p| {
                        let id = s(&p["body"], "id");
                        (!id.is_empty()).then(|| (id.to_owned(), self.persona_sigil_spec(id, wf)))
                    })
                    .collect()
            };
            self.stage.usage_sigils_generation = generation;
            self.stage.usage_sigils_work = Some(self.work.clone());
        }
        let assessments = self.snapshot.assessments.len();
        if let Some(reference) = self.usage.show(
            ui,
            &self.root,
            &mut self.work,
            &activities,
            &self.snapshot.status,
            &self.stage.usage_sigils,
            assessments,
        ) {
            self.open_resource(&ctx, reference);
        }
    }
}

/// Distinct window ID per tool size tier so opening a standard 74%×92% tool
/// (e.g. Responsibilities) never shrinks 92%×92% canvas tools (Files / Delivery),
/// the 1360px Persona Observatory family (Profile / Character Lab / Atlas),
/// or the 88%×88% Usage console via egui's persisted window size.
fn tool_sheet_id(tool: Tool) -> &'static str {
    match tool {
        Tool::Artifacts | Tool::Delivery => "stage-tool-sheet-canvas",
        Tool::Profile | Tool::Character | Tool::Atlas => "stage-tool-sheet-persona",
        Tool::Usage => "stage-tool-sheet-usage",
        _ => TOOL_SHEET_ID,
    }
}

fn is_tool_sheet_layer(layer: egui::LayerId) -> bool {
    layer.order == egui::Order::Foreground
        && [
            TOOL_SHEET_ID,
            "stage-tool-sheet-canvas",
            "stage-tool-sheet-persona",
            "stage-tool-sheet-usage",
        ]
        .into_iter()
        .any(|id| layer.id == egui::Id::new(id))
}

/// Hue for a persona's live state.
pub(crate) fn state_color(state: model::NowState, p: theme::Palette) -> Color32 {
    use model::NowState::*;
    match state {
        Thinking | Acting => p.teal,
        Uncertain => p.coral,
        Ready => p.green,
        Waiting | Invited | Paused => p.amber,
        Canceled => p.coral,
        Declined | Departed | Stopped | Idle | Retired => p.muted,
    }
}

fn apply_dock_output(
    ctx: &egui::Context,
    dock_out: &stream::DockOutput,
    ledger: &crate::desktop::delta::FileRevisionLedger,
    stream: &mut stream::StreamMonitorState,
    delta_view: &mut canvas::StageDeltaView,
) {
    if let Some(rev_id) = dock_out.open_delta_on_stage {
        if stream.size == stream::DockSize::Expanded {
            stream.set_size(stream::DockSize::Docked);
        }
        let persona_for_rev = ledger
            .revision_by_id(rev_id)
            .map(|r| r.persona_id.as_str())
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        delta_view.open_revision(rev_id, persona_for_rev, true);
        ctx.request_repaint();
    } else if let Some(rev_id) = dock_out.select_revision {
        delta_view.selected_rev_id = Some(rev_id);
        delta_view.follow_live = false;
        ctx.request_repaint();
    }
}

/// Stylized 16px Persona Studio amber compass-star/diamond monogram.
fn paint_studio_monogram(ui: &mut Ui, p: theme::Palette) {
    let (rect, _) = ui.allocate_exact_size(egui::Vec2::splat(16.0_f32), egui::Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let painter = ui.painter();
    let c = rect.center();
    let r = 7.2_f32;
    let w = 2.4_f32;
    let star_fill = p.amber;
    let halo_pts = vec![
        egui::pos2(c.x, c.y - r),
        egui::pos2(c.x + r, c.y),
        egui::pos2(c.x, c.y + r),
        egui::pos2(c.x - r, c.y),
    ];
    painter.add(egui::Shape::closed_line(
        halo_pts,
        Stroke::new(0.8_f32, star_fill.gamma_multiply(0.32_f32)),
    ));
    let vert = vec![
        egui::pos2(c.x, c.y - r),
        egui::pos2(c.x + w, c.y),
        egui::pos2(c.x, c.y + r),
        egui::pos2(c.x - w, c.y),
    ];
    let horiz = vec![
        egui::pos2(c.x + r, c.y),
        egui::pos2(c.x, c.y + w),
        egui::pos2(c.x - r, c.y),
        egui::pos2(c.x, c.y - w),
    ];
    painter.add(egui::Shape::convex_polygon(vert, star_fill, Stroke::NONE));
    painter.add(egui::Shape::convex_polygon(horiz, star_fill, Stroke::NONE));
    painter.circle_filled(c, 1.4_f32, p.panel);
}

fn top_bar_divider(ui: &mut Ui, p: theme::Palette) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(4.0_f32, 16.0_f32), egui::Sense::hover());
    ui.painter().line_segment(
        [egui::pos2(rect.center().x, rect.top()), egui::pos2(rect.center().x, rect.bottom())],
        Stroke::new(1.0_f32, p.hairline),
    );
}

fn format_colab_cu_burned(cu: f64) -> String {
    if cu >= 0.1_f64 {
        format!("{cu:.1}")
    } else {
        format!("{cu:.2}")
    }
}

struct StageColabReceiptCache {
    ws_dir: PathBuf,
    calls_len: usize,
    last_call_ts: u64,
    receipt_last: Option<(u64, f64)>,
    receipt_delta: Option<f64>,
}

fn delivery_review_brief(model: &StageModel, reference: &str) -> (String, bool) {
    let Some(d) = model.delivery(reference) else {
        return (String::new(), false);
    };
    let current_brief = model
        .work(&d.work)
        .map(|w| w.brief.trim())
        .unwrap_or("");
    let mandate = d.mandate.trim();
    let brief = if !mandate.is_empty() {
        mandate
    } else {
        current_brief
    };
    let brief_amended =
        !mandate.is_empty() && !current_brief.is_empty() && mandate != current_brief;
    (brief.to_owned(), brief_amended)
}

struct StageColabUsage {
    is_colab: bool,
    estimated_cu_burned: Option<f64>,
    observed_cu_delta: Option<f64>,
    used_cu: Option<f64>,
    remaining_cu: Option<f64>,
    live_rate_hourly: Option<f64>,
    accelerator_label: Option<String>,
    colab_tok_s: Option<f64>,
}

fn resolve_stage_colab_usage(
    tracker: &crate::desktop::llm_tracker::TrackerController,
    root: &std::path::Path,
    canonical_root: &std::path::Path,
    receipt_cache: &mut Option<StageColabReceiptCache>,
    route_is_colab: bool,
    route_explicitly_non_colab: bool,
    colab_hint: Option<&crate::desktop::llm_tracker::store::TopBarColabHint>,
) -> StageColabUsage {
    let ws_match = tracker
        .workspaces
        .iter()
        .find(|w| w.dir.as_path() == root || w.dir.as_path() == canonical_root);

    let ws_is_colab = ws_match.is_some_and(|w| w.is_colab_cli_configured);
    let (receipt_last, receipt_delta) = if let Some(ws) = ws_match {
        let calls_len = ws.calls.len();
        let last_call_ts = ws
            .calls
            .last()
            .map(|c| c.updated_unix.max(c.created_unix))
            .unwrap_or(0);
        if let Some(cached) = receipt_cache.as_ref().filter(|c| {
            c.ws_dir == ws.dir && c.calls_len == calls_len && c.last_call_ts == last_call_ts
        }) {
            (cached.receipt_last, cached.receipt_delta)
        } else {
            let mut balance_points: Vec<(u64, f64)> = Vec::new();
            for call in &ws.calls {
                let Some(bal) = call
                    .colab_runtime
                    .as_ref()
                    .and_then(|rt| rt.cu_balance_snapshot)
                    .filter(|b| b.is_finite() && *b >= 0.0_f64)
                else {
                    continue;
                };
                let ts = call.updated_unix.max(call.created_unix);
                if ts > 0 {
                    balance_points.push((ts, bal));
                }
            }
            balance_points.sort_by_key(|&(ts, _)| ts);
            let receipt_last = balance_points.last().copied();
            let receipt_delta = if balance_points.len() >= 2 {
                let first_ts = balance_points[0].0;
                let last_ts = balance_points[balance_points.len() - 1].0;
                if last_ts > first_ts {
                    const MAX_SESSION_GAP_SECS: u64 = 7200;
                    let mut drop_sum = 0.0_f64;
                    let mut prev = balance_points[0];
                    for &cur in &balance_points[1..] {
                        if cur.0.saturating_sub(prev.0) <= MAX_SESSION_GAP_SECS && cur.1 <= prev.1 {
                            drop_sum += prev.1 - cur.1;
                        }
                        prev = cur;
                    }
                    drop_sum.is_finite().then_some(drop_sum.max(0.0_f64))
                } else {
                    None
                }
            } else {
                None
            };
            *receipt_cache = Some(StageColabReceiptCache {
                ws_dir: ws.dir.clone(),
                calls_len,
                last_call_ts,
                receipt_last,
                receipt_delta,
            });
            (receipt_last, receipt_delta)
        }
    } else {
        (None, None)
    };
    let receipt_last_bal = receipt_last.map(|(_, b)| b);

    let rollup_colab = tracker
        .rollup
        .as_deref()
        .filter(|r| match &r.scope {
            crate::desktop::llm_tracker::store::TrackerScope::Workspace(dir) => {
                dir.as_path() == root || ws_match.is_some_and(|w| &w.dir == dir)
            }
            crate::desktop::llm_tracker::store::TrackerScope::Task { workspace, .. } => {
                workspace.as_path() == root || ws_match.is_some_and(|w| &w.dir == workspace)
            }
            crate::desktop::llm_tracker::store::TrackerScope::Global => false,
        })
        .map(|r| &r.colab_summary);

    let live_connected = tracker.colab_live.as_ref().filter(|s| s.connected);

    // Prefer the normalized merged non-overlapping wall-clock CU estimate computed by `llm_tracker`.
    let estimated_cu_burned = Some(tracker.workspace_summary.colab_estimated_cu_burned)
        .filter(|cu| cu.is_finite() && *cu > 0.005_f64)
        .or_else(|| {
            rollup_colab
                .map(|c| c.estimated_cu_burned)
                .filter(|cu| cu.is_finite() && *cu > 0.005_f64)
        });
    // Include a live `colab usage` drop when receipts haven't captured the latest balance tick yet
    // and the last call in this workspace happened within the past 5 minutes.
    let live_fallback_delta = receipt_last.and_then(|(last_ts, last_bal)| {
        let snap = live_connected?;
        let live_bal = snap.balance_compute_units.filter(|b| b.is_finite() && *b >= 0.0_f64)?;
        (snap.retrieved_unix > last_ts
            && snap.retrieved_unix.saturating_sub(last_ts) <= 300
            && last_bal > live_bal + 0.005_f64)
            .then_some(last_bal - live_bal)
    });
    let observed_cu_delta = tracker
        .workspace_summary
        .colab_observed_cu_delta
        .or_else(|| rollup_colab.and_then(|c| c.observed_cu_delta))
        .or(receipt_delta)
        .filter(|d| d.is_finite() && *d > 0.005_f64)
        .or(live_fallback_delta);
    // Prefer real observed CU balance delta whenever available and positive; only fall back
    // to the merged non-overlapping wall-time estimate before live balance updates arrive.
    let used_cu = observed_cu_delta.or(estimated_cu_burned);

    let remaining_cu = tracker
        .workspace_summary
        .colab_live_balance_cu
        .or_else(|| live_connected.and_then(|s| s.balance_compute_units))
        .or_else(|| colab_hint.and_then(|h| h.live_balance_cu))
        .or_else(|| rollup_colab.and_then(|c| c.live_balance_cu))
        .or_else(|| rollup_colab.and_then(|c| c.cu_balance_last))
        .or(receipt_last_bal)
        .filter(|b| b.is_finite());

    let live_confirmed_idle = live_connected.is_some_and(|s| {
        s.active_assignments == Some(0)
            || s.consumption_rate_hourly
                .is_some_and(|r| r.is_finite() && r <= 0.0_f64)
    });
    let live_rate_hourly = if live_confirmed_idle {
        None
    } else {
        live_connected
            .and_then(|s| s.consumption_rate_hourly)
            .filter(|r| r.is_finite() && *r > 0.0_f64)
            .or_else(|| {
                colab_hint
                    .and_then(|h| h.live_consumption_rate_hourly)
                    .or_else(|| rollup_colab.and_then(|c| c.live_consumption_rate_hourly))
                    .filter(|r| r.is_finite() && *r > 0.0_f64)
            })
    };

    let is_colab = !route_explicitly_non_colab
        && (colab_hint.is_some_and(|h| h.colab_only || h.colab_configured_empty)
            || route_is_colab
            || ws_is_colab);

    StageColabUsage {
        is_colab,
        estimated_cu_burned,
        observed_cu_delta,
        used_cu,
        remaining_cu,
        live_rate_hourly,
        accelerator_label: colab_hint.and_then(|h| h.accelerator_label.clone()),
        colab_tok_s: colab_hint.and_then(|h| h.colab_tok_s),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColabTopbarStatus {
    Running,
    Provisioning,
    Stopping,
    Stopped,
}

/// Topbar LLM/Colab pill for Stage: when running on Google Colab without a quota alert,
/// clearly separates this workspace's estimated/observed CU spend from the remaining account
/// balance (`Colab · 2.67M · ~3.1 CU · 2455.5 left` / `Colab · 2455.5 CU left`), never
/// rendering a bare remaining balance like `"2455.5 CU"` right next to consumed tokens.
#[allow(clippy::too_many_arguments)]
fn paint_stage_tracker_pill(
    ui: &mut Ui,
    tracker: &crate::desktop::llm_tracker::TrackerController,
    root: &std::path::Path,
    canonical_root: &std::path::Path,
    receipt_cache: &mut Option<StageColabReceiptCache>,
    route_is_colab: bool,
    route_explicitly_non_colab: bool,
    colab_status: ColabTopbarStatus,
    compact: bool,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let summary = &tracker.workspace_summary;
    let has_alert = summary.has_actionable_quota_alert(false);
    let colab_hint = crate::desktop::llm_tracker::store::topbar_colab_hint(
        false,
        summary.calls,
        summary.total_tokens,
    );
    let colab = resolve_stage_colab_usage(
        tracker,
        root,
        canonical_root,
        receipt_cache,
        route_is_colab,
        route_explicitly_non_colab,
        colab_hint.as_ref(),
    );
    if has_alert || !colab.is_colab {
        return crate::desktop::llm_tracker::ui::paint_topbar_pill(
            ui,
            summary,
            false,
            compact,
            p,
            dark,
        );
    }

    crate::desktop::llm_tracker::register_repaint_ctx(ui.ctx());
    let burned = colab.used_cu.map(format_colab_cu_burned);
    let live_bal = colab.remaining_cu;
    let unknown_tokens_only = summary.unreported_token_calls > 0 && summary.total_tokens == 0;
    let unknown_cost_zero = summary.unreported_cost_calls > 0 && summary.actual_usd <= 0.0;
    let cost_or_tokens_unknown = unknown_tokens_only || unknown_cost_zero;
    let has_unknown_usage = summary.unreported_cost_calls > 0
        || summary.unreported_token_calls > 0
        || summary.uncertain_calls > 0;

    let text = if colab_status == ColabTopbarStatus::Provisioning {
        if summary.has_data && summary.total_tokens > 0 {
            format!(
                "Colab · Starting… · {} tok",
                crate::desktop::llm_tracker::ui::compact_tokens(summary.total_tokens)
            )
        } else {
            "Colab · Starting…".to_owned()
        }
    } else if colab_status == ColabTopbarStatus::Stopping {
        "Colab · Stopping…".to_owned()
    } else if !summary.has_data {
        match (burned.as_deref(), live_bal) {
            (Some(b), Some(bal)) if !compact => format!("Colab · ~{b} CU · {bal:.1} left"),
            (Some(b), _) => format!("Colab · ~{b} CU"),
            (None, Some(bal)) => format!("Colab · {bal:.1} CU left"),
            (None, None) => "Colab · 0 tok".to_owned(),
        }
    } else {
        let tok_with_unit = if summary.unreported_token_calls == 0 {
            format!(
                "{} tok",
                crate::desktop::llm_tracker::ui::compact_tokens(summary.total_tokens)
            )
        } else if summary.total_tokens > 0 {
            format!(
                "{} tok + {}?",
                crate::desktop::llm_tracker::ui::compact_tokens(summary.total_tokens),
                summary.unreported_token_calls,
            )
        } else {
            "unknown".to_owned()
        };
        let unknown_suffix = if unknown_cost_zero && !unknown_tokens_only {
            " · unknown"
        } else {
            ""
        };
        let fmt_market_short = |usd: f64| -> String {
            if usd >= 0.001 {
                format!("~{}", crate::desktop::llm_tracker::ui::fmt_usd_short(usd))
            } else {
                "<$0.001".to_owned()
            }
        };
        let fmt_actual_short = |usd: f64| -> String {
            if usd >= 0.001 {
                crate::desktop::llm_tracker::ui::fmt_usd_short(usd)
            } else {
                "<$0.001".to_owned()
            }
        };
        if compact {
            match (burned.as_deref(), live_bal) {
                (Some(b), _) => format!("Colab · {tok_with_unit} · ~{b} CU{unknown_suffix}"),
                (None, Some(bal)) => {
                    format!("Colab · {tok_with_unit} · {bal:.1} CU left{unknown_suffix}")
                }
                (None, None) => {
                    if unknown_tokens_only {
                        "Colab · unknown".to_owned()
                    } else {
                        let eq_compact = if cost_or_tokens_unknown {
                            Some("unknown".to_owned())
                        } else if summary.unreported_token_calls > 0
                            && summary.market_equiv_usd > 1e-9
                        {
                            Some(format!(
                                "{} + {}?",
                                fmt_market_short(summary.market_equiv_usd),
                                summary.unreported_token_calls,
                            ))
                        } else if summary.unreported_cost_calls > 0 && summary.actual_usd > 1e-9 {
                            Some(format!(
                                "{} + {}?",
                                fmt_actual_short(summary.actual_usd),
                                summary.unreported_cost_calls,
                            ))
                        } else if summary.unreported_cost_calls > 0 {
                            Some("unknown".to_owned())
                        } else if summary.market_equiv_usd > 1e-9 {
                            Some(fmt_market_short(summary.market_equiv_usd))
                        } else {
                            None
                        };
                        match eq_compact {
                            Some(eq) => format!("Colab · {tok_with_unit} · {eq}"),
                            None => format!("Colab · {tok_with_unit}"),
                        }
                    }
                }
            }
        } else {
            let cache_part = summary
                .cache_hit_pct
                .map(|pct| format!(" · {:.0}% cache", pct))
                .unwrap_or_default();
            let eq_full = || -> Option<String> {
                if cost_or_tokens_unknown {
                    Some("unknown".to_owned())
                } else if summary.unreported_token_calls > 0 && summary.market_equiv_usd > 1e-9 {
                    Some(format!(
                        "{} + {} unknown eq",
                        fmt_market_short(summary.market_equiv_usd),
                        summary.unreported_token_calls,
                    ))
                } else if summary.unreported_cost_calls > 0 && summary.actual_usd > 1e-9 {
                    Some(format!(
                        "{} + {} unknown",
                        fmt_actual_short(summary.actual_usd),
                        summary.unreported_cost_calls,
                    ))
                } else if summary.unreported_cost_calls > 0 {
                    Some("unknown".to_owned())
                } else if summary.market_equiv_usd > 1e-9 {
                    Some(format!("{} eq", fmt_market_short(summary.market_equiv_usd)))
                } else {
                    None
                }
            };
            match (burned.as_deref(), live_bal) {
                (Some(b), Some(bal)) => {
                    format!(
                        "Colab · {tok_with_unit}{cache_part} · ~{b} CU · {bal:.1} left{unknown_suffix}"
                    )
                }
                (None, Some(bal)) => {
                    format!("Colab · {tok_with_unit}{cache_part} · {bal:.1} CU left{unknown_suffix}")
                }
                (Some(b), None) => match eq_full() {
                    Some(eq) => format!("Colab · {tok_with_unit}{cache_part} · ~{b} CU · {eq}"),
                    None => format!("Colab · {tok_with_unit}{cache_part} · ~{b} CU"),
                },
                (None, None) => match eq_full() {
                    Some(eq) => format!("Colab · {tok_with_unit}{cache_part} · {eq}"),
                    None => format!("Colab · {tok_with_unit}{cache_part}"),
                },
            }
        }
    };

    let (fill, border, dot_tone) = if summary.has_data && has_unknown_usage {
        (
            p.panel
                .lerp_to_gamma(p.amber, if dark { 0.16_f32 } else { 0.10_f32 }),
            p.amber.gamma_multiply(0.55_f32),
            p.amber,
        )
    } else {
        match colab_status {
            ColabTopbarStatus::Running => (
                if summary.has_data {
                    p.panel
                        .lerp_to_gamma(p.green, if dark { 0.13_f32 } else { 0.08_f32 })
                } else {
                    p.field
                },
                if summary.has_data {
                    p.green.gamma_multiply(0.50_f32)
                } else {
                    p.border
                },
                p.green,
            ),
            ColabTopbarStatus::Provisioning => (
                p.panel
                    .lerp_to_gamma(p.accent, if dark { 0.14_f32 } else { 0.09_f32 }),
                p.accent.gamma_multiply(0.55_f32),
                p.accent,
            ),
            ColabTopbarStatus::Stopping => (
                p.panel
                    .lerp_to_gamma(p.amber, if dark { 0.12_f32 } else { 0.08_f32 }),
                p.amber.gamma_multiply(0.45_f32),
                p.amber,
            ),
            ColabTopbarStatus::Stopped => (
                if summary.has_data {
                    p.panel
                        .lerp_to_gamma(p.amber, if dark { 0.07_f32 } else { 0.045_f32 })
                } else {
                    p.field
                },
                if summary.has_data {
                    p.amber.gamma_multiply(0.32_f32)
                } else {
                    p.border
                },
                p.amber,
            ),
        }
    };
    let label_for_a11y = text.clone();
    let galley = ui.painter().layout_no_wrap(
        text,
        egui::FontId::monospace(11.0_f32),
        egui::Color32::PLACEHOLDER,
    );
    let w = (galley.size().x + 28.0_f32).ceil();
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, 26.0_f32), egui::Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            ui.is_enabled(),
            label_for_a11y.clone(),
        )
    });
    let bg = if resp.hovered() {
        fill.lerp_to_gamma(p.hover, 0.45_f32)
    } else {
        fill
    };
    let ink = if summary.has_data && cost_or_tokens_unknown {
        p.ink_on(p.amber, bg)
    } else if summary.has_data {
        p.ink_on(p.text, bg)
    } else {
        p.ink_on(p.muted, bg)
    };
    let dot_col = p.ink_on(dot_tone, bg);
    ui.painter().rect(
        rect,
        egui::CornerRadius::same(13),
        bg,
        Stroke::new(0.85_f32, border),
        egui::StrokeKind::Inside,
    );
    if rect.width() > 26.0_f32 {
        ui.painter().line_segment(
            [
                egui::pos2(rect.left() + 11.0_f32, rect.top() + 1.0_f32),
                egui::pos2(rect.right() - 11.0_f32, rect.top() + 1.0_f32),
            ],
            Stroke::new(0.85_f32, p.specular),
        );
    }
    let dot_c = egui::pos2(rect.left() + 11.0_f32, rect.center().y);
    match colab_status {
        ColabTopbarStatus::Running => {
            ui.painter()
                .circle_filled(dot_c, 4.5_f32, dot_col.gamma_multiply(0.24_f32));
            ui.painter().circle_filled(dot_c, 2.7_f32, dot_col);
        }
        ColabTopbarStatus::Provisioning => {
            let phase = 0.45_f32
                + 0.55_f32
                    * (((ui.input(|i| i.time) * 3.2_f64).sin() as f32) * 0.5_f32 + 0.5_f32);
            ui.painter()
                .circle_filled(dot_c, 4.8_f32, dot_col.gamma_multiply(0.28_f32 * phase));
            ui.painter().circle_filled(dot_c, 2.7_f32, dot_col);
        }
        ColabTopbarStatus::Stopping => {
            ui.painter().circle_filled(dot_c, 2.7_f32, dot_col);
        }
        ColabTopbarStatus::Stopped => {
            ui.painter()
                .circle_filled(dot_c, 2.8_f32, dot_col.gamma_multiply(0.16_f32));
            ui.painter()
                .circle_stroke(dot_c, 2.8_f32, Stroke::new(1.3_f32, dot_col));
        }
    }
    ui.painter().galley(
        egui::pos2(rect.left() + 20.0_f32, rect.center().y - galley.size().y * 0.5_f32),
        galley,
        ink,
    );

    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_ui(|ui| {
            let status_hdr = match colab_status {
                ColabTopbarStatus::Running => "Google Colab Tracker · Running",
                ColabTopbarStatus::Provisioning => "Google Colab Tracker · Provisioning…",
                ColabTopbarStatus::Stopping => "Google Colab Tracker · Stopping…",
                ColabTopbarStatus::Stopped => "Google Colab Tracker · Stopped",
            };
            let call_word = |n: u64| if n == 1 { "call" } else { "calls" };
            let tokens_tip = if summary.unreported_token_calls > 0 && summary.total_tokens == 0 {
                format!(
                    "unknown ({} {} unreported)",
                    summary.unreported_token_calls,
                    call_word(summary.unreported_token_calls),
                )
            } else if summary.unreported_token_calls > 0 {
                format!(
                    "{} (+ {} {} unreported)",
                    crate::desktop::llm_tracker::ui::fmt_int(summary.total_tokens),
                    summary.unreported_token_calls,
                    call_word(summary.unreported_token_calls),
                )
            } else {
                crate::desktop::llm_tracker::ui::fmt_int(summary.total_tokens)
            };
            let actual_tip = if summary.unreported_cost_calls == 0 {
                if summary.actual_usd <= 1e-9 && summary.measured_cost_calls == 0 {
                    "Colab CU (no direct USD API)".to_owned()
                } else if summary.actual_usd > 1e-9 && summary.actual_usd < 0.0001 {
                    "<$0.0001".to_owned()
                } else {
                    crate::desktop::llm_tracker::ui::fmt_usd(summary.actual_usd)
                }
            } else if summary.actual_usd >= 0.0001 {
                format!(
                    "{} + {} unknown",
                    crate::desktop::llm_tracker::ui::fmt_usd(summary.actual_usd),
                    summary.unreported_cost_calls,
                )
            } else if summary.actual_usd > 1e-9 {
                format!("<$0.0001 + {} unknown", summary.unreported_cost_calls)
            } else {
                "unknown".to_owned()
            };
            let market_tip = if summary.unreported_token_calls == 0 {
                if summary.market_equiv_usd >= 0.0001 {
                    format!(
                        "~{}",
                        crate::desktop::llm_tracker::ui::fmt_usd(summary.market_equiv_usd)
                    )
                } else if summary.market_equiv_usd > 1e-9 {
                    "<$0.0001".to_owned()
                } else {
                    "—".to_owned()
                }
            } else if summary.total_tokens > 0 && summary.market_equiv_usd >= 0.0001 {
                format!(
                    "~{} + {} unknown",
                    crate::desktop::llm_tracker::ui::fmt_usd(summary.market_equiv_usd),
                    summary.unreported_token_calls,
                )
            } else if summary.total_tokens > 0 && summary.market_equiv_usd > 1e-9 {
                format!("<$0.0001 + {} unknown", summary.unreported_token_calls)
            } else {
                "unknown".to_owned()
            };
            let mut tip = format!(
                "{status_hdr} ({} {})\nWorkspace tokens: {tokens_tip}\nActual paid: {actual_tip}\nCommercial API market value: {market_tip}",
                crate::desktop::llm_tracker::ui::fmt_int(summary.calls),
                call_word(summary.calls),
            );
            if summary.uncertain_calls > 0 {
                tip.push_str(&format!(
                    "\nUncertain (Lane C): {} {} dispatched before crash — remote tokens & cost unknown",
                    summary.uncertain_calls,
                    call_word(summary.uncertain_calls),
                ));
            }
            if let Some(accel) = &colab.accelerator_label {
                tip.push_str(&format!("\nColab runtime: {accel}"));
            }
            if let Some(est) = colab.estimated_cu_burned {
                tip.push_str(&format!("\nEstimated inference spend: ~{est:.2} CU"));
            }
            if let Some(obs) = colab.observed_cu_delta {
                tip.push_str(&format!("\nObserved receipt CU delta: {obs:.2} CU"));
            }
            if let Some(bal) = live_bal {
                tip.push_str(&format!("\nRemaining Colab CU balance: {bal:.1} CU left"));
            }
            if colab_status == ColabTopbarStatus::Running {
                if let Some(rate) = colab.live_rate_hourly {
                    tip.push_str(&format!("\nLive Colab burn rate: {rate:.2} CU/hr"));
                }
            }
            if let Some(tps) = colab.colab_tok_s {
                tip.push_str(&format!("\nColab throughput: {tps:.1} tok/s"));
            }
            if let Some(pct) = summary.cache_hit_pct {
                tip.push_str(&format!("\nPrompt cache hit: {pct:.1}%"));
            }
            tip.push_str("\nClick to open Live LLM Tracker");
            ui.label(tip);
        })
        .clicked()
}

fn is_colab_route(route: &str) -> bool {
    matches!(route, "Google Colab CLI" | "Google Colab")
}

fn is_featured_route(route: &str) -> bool {
    route == "Local LLM" || is_colab_route(route)
}

fn route_display_label(route: &str) -> &str {
    if is_colab_route(route) {
        "Google Colab"
    } else {
        route
    }
}

fn active_route_summary(model: &StageModel) -> Option<String> {
    let route = model
        .workspace_route_label
        .as_deref()
        .filter(|r| is_featured_route(r))?;
    let display_label = route_display_label(route);
    let mut models: Vec<&str> = model
        .personas
        .iter()
        .filter(|pr| pr.provider_route == route)
        .map(|pr| pr.model.trim())
        .filter(|m| !m.is_empty())
        .collect();
    models.sort_unstable();
    models.dedup();
    match models.as_slice() {
        [only] => Some(format!("{display_label} · {only}")),
        [first, rest @ ..] => Some(format!("{display_label} · {first} (+{})", rest.len())),
        [] => Some(display_label.to_owned()),
    }
}

/// Pixel-fit Inter SemiBold workspace switcher (`<= 248px`) with humanized display name
/// and subtle clickable chevron — truncates cleanly at exact glyph pixel width so
/// top-bar pills never crowd or clip.
fn paint_workspace_switcher(
    ui: &mut Ui,
    display_name: &str,
    raw_slug: &str,
    max_pill_w: f32,
    viewport_w: f32,
    p: theme::Palette,
) -> bool {
    let title_size = if viewport_w < 1120.0_f32 {
        13.5_f32
    } else {
        14.0_f32
    };
    let pad_l = 6.0_f32;
    let pad_r = 6.0_f32;
    let chev_gap = 5.0_f32;
    let chev_sz = 9.0_f32;
    let chrome_w = pad_l + chev_gap + chev_sz + pad_r;
    let hard_cap = max_pill_w.min(WORKSPACE_SLUG_MAX_W).max(chrome_w + 36.0_f32);
    let max_text_w = (hard_cap - chrome_w).max(36.0_f32);

    let title_galley =
        egui::WidgetText::from(design::semibold(display_name, title_size).color(p.text))
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Truncate),
                max_text_w,
                egui::FontSelection::Default,
            );
    let gsz = title_galley.size();
    let btn_w = (chrome_w + gsz.x.min(max_text_w)).ceil().min(hard_cap);
    let btn_h = 26.0_f32;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(btn_w, btn_h), egui::Sense::click());
    let tip = if display_name != raw_slug && !raw_slug.is_empty() {
        format!("Switch workspace ({display_name} · {raw_slug})")
    } else {
        format!("Switch workspace ({display_name})")
    };
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, tip.clone()));
    let hovered = resp.hovered() || resp.has_focus();
    let painter = ui.painter();
    if hovered {
        painter.rect_filled(rect, egui::CornerRadius::same(7), p.hover);
    }
    if resp.has_focus() {
        painter.rect_stroke(
            rect,
            egui::CornerRadius::same(7),
            Stroke::new(1.1_f32, p.accent),
            egui::StrokeKind::Inside,
        );
    }
    let cy = rect.center().y;
    let text_clip = egui::Rect::from_min_max(
        egui::pos2(rect.left() + pad_l, rect.top()),
        egui::pos2(
            (rect.right() - pad_r - chev_sz - chev_gap + 1.0_f32).max(rect.left() + pad_l),
            rect.bottom(),
        ),
    );
    painter
        .with_clip_rect(text_clip.intersect(ui.clip_rect()))
        .galley(
            egui::pos2(rect.left() + pad_l, cy - gsz.y * 0.5_f32),
            title_galley,
            p.text,
        );
    let chev_col = if hovered { p.text } else { p.muted_subtle() };
    let chev_rect = egui::Rect::from_center_size(
        egui::pos2(rect.right() - pad_r - chev_sz * 0.5_f32, cy + 0.5_f32),
        egui::Vec2::splat(chev_sz),
    );
    theme::paint_icon(painter, chev_rect, Icon::ChevronDown, chev_col);
    let mut resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if resp.hovered() {
        resp = resp.on_hover_text(tip);
    }
    resp.clicked()
}

/// Quiet breadcrumb work scope switcher (only shown when multiple works exist).
/// When scoped to a single work, renders an unmistakable active-scope pill with an inline `×`
/// quick-reset button (in addition to `Esc` dismissal).
#[allow(clippy::too_many_arguments)]
fn paint_scope_switcher(
    ui: &mut Ui,
    model: &StageModel,
    scoped: Option<&str>,
    viewport_w: f32,
    scope_budget: f32,
    p: theme::Palette,
    dark: bool,
    actions: &mut Actions,
) {
    ui.add(
        egui::Label::new(
            RichText::new("/")
                .size(12.5_f32)
                .color(p.muted_subtle()),
        )
        .selectable(false),
    );
    let popup_id = egui::Id::new("stage-top-scope-menu");
    let popup_open = egui::Popup::is_id_open(ui.ctx(), popup_id);
    let scoped_full_title = scoped.map(|id| model.work_title(id));
    let scope_label = match scoped_full_title {
        Some(title) => {
            let max_chars = if scope_budget < 120.0_f32 || ui.available_width() < 220.0_f32 {
                12
            } else if scope_budget < 170.0_f32 {
                16
            } else if scope_budget < 235.0_f32 {
                20
            } else if scope_budget < 310.0_f32 {
                26
            } else {
                32
            };
            model::clip(title, max_chars)
        }
        None if viewport_w < 1140.0_f32 || scope_budget < 140.0_f32 => {
            format!("All ({})", model.works.len())
        }
        None => format!("All works ({})", model.works.len()),
    };
    let label_rt = if scoped.is_some() {
        design::semibold(&scope_label, 12.0_f32).color(Color32::PLACEHOLDER)
    } else {
        design::medium(&scope_label, 12.0_f32).color(Color32::PLACEHOLDER)
    };
    let galley = egui::WidgetText::from(label_rt).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    let gsz = galley.size();
    let pad_x = 9.0_f32;
    let dot_zone = if scoped.is_some() { 10.0_f32 } else { 0.0_f32 };
    let chev_gap = 5.0_f32;
    let chev_sz = 8.5_f32;
    let main_w = (pad_x + dot_zone + gsz.x + chev_gap + chev_sz + pad_x).ceil();
    let clear_w = if scoped.is_some() { 22.0_f32 } else { 0.0_f32 };
    let total_w = main_w + clear_w;
    let btn_h = 26.0_f32;

    let menu_resp = if let Some(full_title) = scoped_full_title {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(total_w, btn_h), egui::Sense::hover());
        let split_x = rect.right() - clear_w;
        let main_rect = egui::Rect::from_min_max(rect.min, egui::pos2(split_x, rect.bottom()));
        let clear_rect = egui::Rect::from_min_max(egui::pos2(split_x, rect.top()), rect.max);

        let mut main_resp =
            ui.interact(main_rect, ui.id().with("stage-top-scope-main"), egui::Sense::click());
        main_resp.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Button,
                true,
                format!("Work scope: {full_title}"),
            )
        });
        let mut clear_resp =
            ui.interact(clear_rect, ui.id().with("stage-top-scope-clear"), egui::Sense::click());
        clear_resp.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Button,
                true,
                "Clear work scope (Show all works)",
            )
        });

        let main_hov = main_resp.hovered() || main_resp.has_focus() || popup_open;
        let clear_hov = clear_resp.hovered() || clear_resp.has_focus();
        let any_focus = main_resp.has_focus() || clear_resp.has_focus();
        let base_mix = if dark { 0.14_f32 } else { 0.09_f32 };
        let hov_mix = if dark { 0.22_f32 } else { 0.15_f32 };
        let base_bg = p.panel.lerp_to_gamma(p.accent, base_mix);
        let hov_bg = p.panel.lerp_to_gamma(p.accent, hov_mix);
        let fg = p.ink_on(p.accent, if main_hov { hov_bg } else { base_bg });
        let clear_fg = p.ink_on(p.accent, if clear_hov { hov_bg } else { base_bg });
        let border = if any_focus {
            Stroke::new(1.15_f32, p.accent)
        } else {
            Stroke::new(0.9_f32, p.border_for(p.accent))
        };

        let painter = ui.painter();
        painter.rect_filled(rect, egui::CornerRadius::same(7), base_bg);
        if main_hov {
            painter.rect_filled(
                main_rect,
                egui::CornerRadius {
                    nw: 7,
                    sw: 7,
                    ne: 0,
                    se: 0,
                },
                hov_bg,
            );
        }
        if clear_hov {
            painter.rect_filled(
                clear_rect,
                egui::CornerRadius {
                    nw: 0,
                    sw: 0,
                    ne: 7,
                    se: 7,
                },
                hov_bg,
            );
        }
        painter.rect_stroke(rect, egui::CornerRadius::same(7), border, egui::StrokeKind::Inside);
        painter.line_segment(
            [
                egui::pos2(split_x, rect.top() + 5.0_f32),
                egui::pos2(split_x, rect.bottom() - 5.0_f32),
            ],
            Stroke::new(0.75_f32, fg.gamma_multiply(0.30_f32)),
        );

        let cy = rect.center().y;
        let dot_c = egui::pos2(main_rect.left() + pad_x + 2.5_f32, cy);
        painter.circle_filled(dot_c, 2.5_f32, fg);
        painter.galley(
            egui::pos2(main_rect.left() + pad_x + dot_zone, cy - gsz.y * 0.5_f32),
            galley,
            fg,
        );
        let chev_rect = egui::Rect::from_center_size(
            egui::pos2(main_rect.right() - pad_x - chev_sz * 0.5_f32, cy + 0.5_f32),
            egui::Vec2::splat(chev_sz),
        );
        theme::paint_icon(painter, chev_rect, Icon::ChevronDown, fg);

        let close_rect = egui::Rect::from_center_size(
            egui::pos2(clear_rect.center().x, cy),
            egui::Vec2::splat(8.5_f32),
        );
        theme::paint_icon(painter, close_rect, Icon::Close, clear_fg);

        clear_resp = clear_resp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Show all works (Esc)");
        if clear_resp.clicked() {
            actions.push(Action::SetScope(None));
        }
        main_resp = main_resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        if !popup_open && main_resp.hovered() {
            main_resp = main_resp.on_hover_text(format!(
                "Scoped to: {full_title}\nClick to switch work · Esc or × to show all works"
            ));
        }
        main_resp
    } else {
        let (rect, mut resp) = ui.allocate_exact_size(egui::vec2(main_w, btn_h), egui::Sense::click());
        resp.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::Button,
                true,
                format!("Work scope: {scope_label}"),
            )
        });
        let hovered = resp.hovered() || resp.has_focus() || popup_open;
        let (bg, fg) = if hovered {
            (p.hover, p.text)
        } else {
            (Color32::TRANSPARENT, p.muted)
        };
        let painter = ui.painter();
        if bg != Color32::TRANSPARENT {
            painter.rect_filled(rect, egui::CornerRadius::same(7), bg);
        }
        if resp.has_focus() {
            painter.rect_stroke(
                rect,
                egui::CornerRadius::same(7),
                Stroke::new(1.1_f32, p.accent),
                egui::StrokeKind::Inside,
            );
        } else if hovered {
            painter.rect_stroke(
                rect,
                egui::CornerRadius::same(7),
                Stroke::new(0.75_f32, p.hairline),
                egui::StrokeKind::Inside,
            );
        }
        let cy = rect.center().y;
        painter.galley(
            egui::pos2(rect.left() + pad_x, cy - gsz.y * 0.5_f32),
            galley,
            fg,
        );
        let chev_rect = egui::Rect::from_center_size(
            egui::pos2(rect.right() - pad_x - chev_sz * 0.5_f32, cy + 0.5_f32),
            egui::Vec2::splat(chev_sz),
        );
        theme::paint_icon(painter, chev_rect, Icon::ChevronDown, fg);

        resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        if !popup_open {
            resp = resp.on_hover_text("Filter Stage by work");
        }
        resp
    };

    egui::Popup::menu(&menu_resp)
        .id(popup_id)
        .align(egui::RectAlign::BOTTOM_START)
        .gap(5.0_f32)
        .frame(top_menu_frame(ui, p))
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.set_width(280.0_f32);
            ui.spacing_mut().item_spacing.y = 2.0_f32;
            let all_label = format!("All works ({})", model.works.len());
            if paint_top_menu_item(
                ui,
                &all_label,
                None,
                if scoped.is_none() { Some("✓") } else { Some("Esc") },
                scoped.is_none(),
                scoped.is_none().then_some(p.accent),
                p,
            ) {
                actions.push(Action::SetScope(None));
                ui.close();
            }
            ui.add_space(2.0_f32);
            design::divider_h(ui);
            ui.add_space(2.0_f32);
            egui::ScrollArea::vertical()
                .id_salt("stage-top-scope-list")
                .max_height(280.0_f32)
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 2.0_f32;
                    for w in &model.works {
                        let active = scoped == Some(w.id.as_str());
                        let title = model::clip(&w.title, 42);
                        let sub = if !w.is_open() {
                            Some("Dissolved")
                        } else if !w.need.trim().is_empty() {
                            Some(w.need.trim())
                        } else {
                            None
                        };
                        if paint_top_menu_item(
                            ui,
                            &title,
                            sub,
                            active.then_some("✓"),
                            active,
                            Some(p.accent),
                            p,
                        ) {
                            actions.push(Action::SetScope(Some(w.id.clone())));
                            ui.close();
                        }
                    }
                });
        });
}

#[derive(Clone, Copy)]
enum PulseMark {
    Solid,
    Half,
    Paused,
    Hollow,
}

/// Signature Ensemble Pulse Ribbon: combines live status mark & count, proportional 28×6px
/// multi-segment Ensemble State Bar (for ensembles of 4+ personas), and live Mind Stream
/// throughput telemetry in a beveled pill (clicking toggles the Living Mind Stream dock).
#[allow(clippy::too_many_arguments)]
fn paint_live_status_beacon(
    ui: &mut Ui,
    model: &StageModel,
    scope_work: Option<&str>,
    running: bool,
    stream: &stream::StreamMonitorState,
    show_whisper: bool,
    show_live_rate: bool,
    tucked_tracker: Option<&crate::desktop::llm_tracker::TopBarSummary>,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let pulse = &model.pulse;
    let (
        total_personas,
        live_n,
        paused_n,
        control_paused,
        uncertain_n,
        ready_n,
        waiting_n,
        stopped_n,
        quiet_n,
        retired_n,
        live_elsewhere,
        bps,
        total_stream_bytes,
        any_streaming,
    ) = if let Some(wid) = scope_work {
        let scoped = model.personas_for_scope(Some(wid));
        let mut total = 0usize;
        let mut live = 0usize;
        let mut paused = 0usize;
        let mut uncertain = 0usize;
        let mut ready = 0usize;
        let mut waiting = 0usize;
        let mut stopped = 0usize;
        let mut quiet = 0usize;
        let mut retired = 0usize;
        let mut sum_bps = 0.0_f32;
        let mut sum_bytes = 0u64;
        let mut streaming = false;
        for pr in &scoped {
            total += 1;
            match pr.state {
                model::NowState::Thinking | model::NowState::Acting => {
                    live += 1;
                    sum_bytes = sum_bytes.saturating_add(pr.stream_bytes);
                    if pr.live_draft.is_some() || pr.stream_bytes > 0 {
                        streaming = true;
                    }
                    if let Some(tr) = stream.trace(&pr.id) {
                        if tr.bytes_per_sec.is_finite() && tr.bytes_per_sec > 0.0_f32 {
                            sum_bps += tr.bytes_per_sec;
                        }
                    }
                }
                model::NowState::Paused | model::NowState::Canceled => paused += 1,
                model::NowState::Uncertain => uncertain += 1,
                model::NowState::Ready | model::NowState::Invited => ready += 1,
                model::NowState::Waiting => waiting += 1,
                model::NowState::Stopped => stopped += 1,
                model::NowState::Retired => retired += 1,
                model::NowState::Idle | model::NowState::Declined | model::NowState::Departed => {
                    quiet += 1;
                }
            }
        }
        let live_elsewhere = if pulse.live == 0 && pulse.calls == 0 && pulse.tools == 0 {
            0usize
        } else {
            let mut live_elsewhere_ids: BTreeSet<&str> = BTreeSet::new();
            for (other_wid, list) in &model.personas_by_work {
                if other_wid.as_str() == wid {
                    continue;
                }
                for pr in list {
                    if pr.state.is_live() {
                        live_elsewhere_ids.insert(pr.id.as_str());
                    }
                }
            }
            for pr in &model.personas {
                if pr.state.is_live() && pr.work.as_deref() != Some(wid) {
                    live_elsewhere_ids.insert(pr.id.as_str());
                }
            }
            live_elsewhere_ids.len()
        };
        let scoped_ctrl_paused = paused > 0
            || (model.work(wid).is_some_and(model::WorkNode::is_open)
                && model.needs.iter().any(|n| {
                    n.kind == model::NeedKind::Paused
                        && (n.reference == "global"
                            || n.reference == "admission"
                            || n.work.as_deref() == Some(wid))
                }));
        (
            total,
            live,
            paused,
            scoped_ctrl_paused,
            uncertain,
            ready,
            waiting,
            stopped,
            quiet,
            retired,
            live_elsewhere,
            sum_bps,
            sum_bytes,
            streaming,
        )
    } else {
        let live = stream::StreamMonitorState::live_count(model).max(pulse.live);
        let paused_personas = model
            .personas
            .iter()
            .filter(|pr| matches!(pr.state, model::NowState::Paused | model::NowState::Canceled))
            .count();
        let sum_bps = stream.total_bytes_per_sec(model);
        let sum_bytes: u64 = model
            .personas
            .iter()
            .filter(|pr| pr.state.is_live())
            .map(|pr| pr.stream_bytes)
            .sum();
        let streaming = model
            .personas
            .iter()
            .any(|pr| pr.state.is_live() && (pr.live_draft.is_some() || pr.stream_bytes > 0));
        (
            model.personas.len(),
            live,
            paused_personas,
            pulse.paused > 0,
            pulse.uncertain,
            pulse.ready,
            pulse.waiting,
            pulse.stopped,
            pulse.quiet,
            pulse.retired,
            0usize,
            sum_bps,
            sum_bytes,
            streaming,
        )
    };
    let hydration = &model.hydration;
    let syncing = !hydration.events_complete && hydration.total_events > hydration.loaded_events;

    let elsewhere_suffix = if live_elsewhere > 0 {
        format!(" · {live_elsewhere} live elsewhere")
    } else {
        String::new()
    };
    let (mark_kind, status_text, tone, live_pulse) = if paused_n > 0 {
        let text = if live_n > 0 {
            format!("{paused_n} paused · {live_n} live{elsewhere_suffix}")
        } else {
            format!("{paused_n} paused{elsewhere_suffix}")
        };
        (PulseMark::Paused, text, p.amber, false)
    } else if live_n > 0 {
        (
            PulseMark::Solid,
            format!("{live_n} live{elsewhere_suffix}"),
            p.teal,
            true,
        )
    } else if control_paused {
        (
            PulseMark::Paused,
            format!("Paused{elsewhere_suffix}"),
            p.amber,
            false,
        )
    } else if pulse.finishing && (pulse.runner || running) {
        (
            PulseMark::Solid,
            format!("Finishing…{elsewhere_suffix}"),
            p.teal,
            false,
        )
    } else if uncertain_n > 0 {
        (
            PulseMark::Half,
            format!("{uncertain_n} uncertain{elsewhere_suffix}"),
            p.coral,
            false,
        )
    } else if ready_n > 0 && (pulse.runner || running) {
        (
            PulseMark::Solid,
            format!("Starting…{elsewhere_suffix}"),
            p.teal,
            false,
        )
    } else if ready_n > 0 {
        (
            PulseMark::Solid,
            format!("{ready_n} ready{elsewhere_suffix}"),
            p.green,
            false,
        )
    } else if waiting_n > 0 || stopped_n > 0 {
        let mut parts: Vec<String> = Vec::with_capacity(3);
        if waiting_n > 0 {
            if stopped_n > 0 || quiet_n > 0 {
                parts.push(format!("{waiting_n} wait"));
            } else {
                parts.push(format!("{waiting_n} waiting"));
            }
        }
        if stopped_n > 0 {
            if waiting_n > 0 || quiet_n > 0 {
                parts.push(format!("{stopped_n} stop"));
            } else {
                parts.push(format!("{stopped_n} stopped"));
            }
        }
        if quiet_n > 0 {
            parts.push(format!("{quiet_n} quiet"));
        }
        let text = format!("{}{elsewhere_suffix}", parts.join(" · "));
        (PulseMark::Half, text, p.amber, false)
    } else if live_elsewhere > 0 {
        let text = if total_personas == 0 {
            format!("{live_elsewhere} live elsewhere")
        } else if retired_n > 0 && retired_n == total_personas {
            format!("{retired_n} retired{elsewhere_suffix}")
        } else {
            let idle_n = total_personas.saturating_sub(retired_n);
            format!("{idle_n} idle{elsewhere_suffix}")
        };
        (PulseMark::Solid, text, p.teal, true)
    } else if retired_n > 0 && retired_n == total_personas {
        (PulseMark::Hollow, format!("{retired_n} retired"), p.muted, false)
    } else if retired_n > 0 {
        let idle_n = total_personas.saturating_sub(retired_n);
        (
            PulseMark::Hollow,
            format!("{idle_n} idle · {retired_n} retired"),
            p.muted,
            false,
        )
    } else {
        (PulseMark::Hollow, format!("{total_personas} idle"), p.muted, false)
    };

    let metrics_text = if live_n > 0 && bps > 0.0_f32 && bps.is_finite() && show_live_rate {
        Some(stream::format_rate(bps.max(1.0_f32)))
    } else if live_n > 0 && total_stream_bytes > 0 && show_live_rate {
        Some(stream::format_bytes(total_stream_bytes))
    } else if show_whisper {
        if syncing {
            Some(format!(
                "syncing {}/{}",
                compact_event_count(hydration.loaded_events),
                compact_event_count(hydration.total_events),
            ))
        } else if live_n > 0 && any_streaming {
            Some("streaming".to_owned())
        } else {
            None
        }
    } else {
        None
    };

    let status_galley = egui::WidgetText::from(
        design::semibold(&status_text, 11.5_f32).color(Color32::PLACEHOLDER),
    )
    .into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    let metrics_galley = metrics_text.as_deref().map(|txt| {
        egui::WidgetText::from(
            RichText::new(txt)
                .monospace()
                .size(10.5_f32)
                .color(Color32::PLACEHOLDER),
        )
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        )
    });

    let show_state_bar =
        total_personas >= 4 && (metrics_galley.is_none() || ui.available_width() >= 210.0_f32);
    let discrete_pips = show_state_bar && total_personas <= 12;
    let pip_w = if total_personas <= 6 { 5.0_f32 } else { 3.5_f32 };
    let pip_gap = 1.5_f32;
    let bar_w = if !show_state_bar {
        0.0_f32
    } else if discrete_pips {
        ((total_personas as f32) * pip_w
            + (total_personas.saturating_sub(1) as f32) * pip_gap
            + 4.0_f32)
            .ceil()
            .max(28.0_f32)
    } else {
        32.0_f32
    };
    let bar_gap = if show_state_bar { 8.0_f32 } else { 0.0_f32 };
    let metrics_zone = metrics_galley
        .as_ref()
        .map_or(0.0_f32, |g| 8.0_f32 + 1.0_f32 + 8.0_f32 + g.size().x);
    let pad_x = 10.0_f32;
    let dot_zone = 9.0_f32;
    let dot_gap = 6.0_f32;
    let btn_w = (pad_x * 2.0_f32
        + dot_zone
        + dot_gap
        + status_galley.size().x
        + bar_gap
        + bar_w
        + metrics_zone)
        .ceil();
    let btn_h = 26.0_f32;

    let (rect, resp) = ui.allocate_exact_size(egui::vec2(btn_w, btn_h), egui::Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Ensemble Pulse")
    });
    let hovered = resp.hovered() || resp.has_focus();
    let open = stream.size != stream::DockSize::Ticker;
    let neutral_idle = tone == p.muted;

    let (fill, ink, border) = if !neutral_idle {
        let mix = if hovered {
            if dark { 0.22_f32 } else { 0.14_f32 }
        } else if open || live_pulse {
            if dark { 0.16_f32 } else { 0.10_f32 }
        } else if dark {
            0.12_f32
        } else {
            0.08_f32
        };
        let bg = p.panel.lerp_to_gamma(tone, mix);
        let fg = p.ink_on(tone, bg);
        let b_col = if hovered || open {
            fg.gamma_multiply(if live_pulse { 0.78_f32 } else { 0.62_f32 })
        } else {
            p.border_for(tone)
        };
        (bg, fg, b_col)
    } else if open {
        let bg = p.panel.lerp_to_gamma(
            p.accent,
            if hovered {
                if dark { 0.17_f32 } else { 0.11_f32 }
            } else if dark {
                0.11_f32
            } else {
                0.07_f32
            },
        );
        let fg = p.ink_on(p.accent, bg);
        (bg, fg, p.border_for(p.accent))
    } else {
        let bg = if hovered {
            p.hover
        } else if dark {
            p.plinth.lerp_to_gamma(p.panel, 0.56_f32)
        } else {
            p.field
        };
        let fg = if hovered { p.text } else { p.muted };
        (
            bg,
            fg,
            if hovered {
                p.border.lerp_to_gamma(p.muted, 0.4_f32)
            } else {
                p.border
            },
        )
    };

    let painter = ui.painter().with_clip_rect(rect.expand(1.0_f32));
    let corner = egui::CornerRadius::same(13);
    painter.rect_filled(rect, corner, fill);
    let stroke_w = if resp.has_focus() {
        1.15_f32
    } else if open || hovered {
        1.05_f32
    } else {
        0.85_f32
    };
    let stroke_col = if resp.has_focus() { p.accent } else { border };
    painter.rect_stroke(
        rect,
        corner,
        Stroke::new(stroke_w, stroke_col),
        egui::StrokeKind::Inside,
    );
    if rect.width() > 26.0_f32 {
        painter.line_segment(
            [
                egui::pos2(rect.left() + 12.0_f32, rect.top() + 1.0_f32),
                egui::pos2(rect.right() - 12.0_f32, rect.top() + 1.0_f32),
            ],
            Stroke::new(0.85_f32, p.specular),
        );
    }

    let cy = rect.center().y;
    let mut x = rect.left() + pad_x;

    // Left: animated / crisp vector status beacon mark
    let dot_c = egui::pos2(x + dot_zone * 0.5_f32, cy);
    if live_pulse {
        let phase = 0.45_f32
            + 0.55_f32 * (((ui.input(|i| i.time) * 3.2_f64).sin() as f32) * 0.5_f32 + 0.5_f32);
        painter.circle_filled(dot_c, 4.8_f32, ink.gamma_multiply(0.24_f32 * phase));
        painter.circle_filled(dot_c, 2.7_f32, ink);
    } else {
        match mark_kind {
            PulseMark::Solid => {
                painter.circle_filled(dot_c, 3.0_f32, ink);
            }
            PulseMark::Half => {
                painter.circle_stroke(dot_c, 3.0_f32, Stroke::new(1.1_f32, ink));
                painter.circle_filled(dot_c, 1.4_f32, ink);
            }
            PulseMark::Paused => {
                let bw = 1.8_f32;
                let bh = 6.8_f32;
                let gap = 1.5_f32;
                painter.rect_filled(
                    egui::Rect::from_center_size(
                        egui::pos2(dot_c.x - (bw + gap) * 0.5_f32, cy),
                        egui::vec2(bw, bh),
                    ),
                    egui::CornerRadius::same(1),
                    ink,
                );
                painter.rect_filled(
                    egui::Rect::from_center_size(
                        egui::pos2(dot_c.x + (bw + gap) * 0.5_f32, cy),
                        egui::vec2(bw, bh),
                    ),
                    egui::CornerRadius::same(1),
                    ink,
                );
            }
            PulseMark::Hollow => {
                painter.circle_stroke(dot_c, 3.0_f32, Stroke::new(1.05_f32, ink));
            }
        }
    }
    x += dot_zone + dot_gap;

    let ssz = status_galley.size();
    painter.galley(egui::pos2(x, cy - ssz.y * 0.5_f32), status_galley, ink);
    x += ssz.x;

    // Center: discrete per-persona pip blocks (`[■][■][■][■]`) inside recessed `p.plinth` track
    // instead of one fused slab.
    if show_state_bar {
        x += bar_gap;
        let track =
            egui::Rect::from_min_size(egui::pos2(x, cy - 3.5_f32), egui::vec2(bar_w, 7.0_f32));
        painter.rect_filled(track, egui::CornerRadius::same(3), p.plinth);
        painter.rect_stroke(
            track,
            egui::CornerRadius::same(3),
            Stroke::new(0.6_f32, p.hairline),
            egui::StrokeKind::Inside,
        );
        let inner = track.shrink2(egui::vec2(2.0_f32, 1.5_f32));
        let active_sum = live_n
            .saturating_add(ready_n)
            .saturating_add(waiting_n)
            .saturating_add(paused_n)
            .saturating_add(uncertain_n);
        let idle_n = total_personas.saturating_sub(active_sum);
        let segments: [(usize, Option<Color32>); 6] = [
            (live_n, Some(p.teal)),
            (ready_n, Some(p.green)),
            (waiting_n, Some(p.amber)),
            (paused_n, Some(p.amber)),
            (uncertain_n, Some(p.coral)),
            (idle_n, None),
        ];
        if discrete_pips {
            let mut sx = inner.left();
            let mut painted = 0usize;
            for (cnt, seg_tone) in segments {
                let seg_col = match seg_tone {
                    Some(t) => p.ink_on(t, p.plinth),
                    None => p.muted.gamma_multiply(if dark { 0.44_f32 } else { 0.50_f32 }),
                };
                for _ in 0..cnt {
                    if painted >= total_personas || sx + 1.0_f32 > inner.right() {
                        break;
                    }
                    let w = pip_w.min((inner.right() - sx).max(1.0_f32));
                    let pip_rect = egui::Rect::from_min_max(
                        egui::pos2(sx, inner.top()),
                        egui::pos2(sx + w, inner.bottom()),
                    );
                    painter.rect_filled(pip_rect, egui::CornerRadius::same(1), seg_col);
                    sx += pip_w + pip_gap;
                    painted += 1;
                }
            }
        } else {
            let total_f = total_personas as f32;
            let mut sx = inner.left();
            let inner_w = inner.width().max(1.0_f32);
            for (cnt, seg_tone) in segments {
                if cnt == 0 || sx >= inner.right() {
                    continue;
                }
                let seg_w = ((cnt as f32 / total_f) * inner_w)
                    .max(2.0_f32)
                    .min(inner.right() - sx);
                let draw_w = (seg_w - 1.0_f32).max(1.5_f32);
                let seg_rect = egui::Rect::from_min_max(
                    egui::pos2(sx, inner.top()),
                    egui::pos2((sx + draw_w).min(inner.right()), inner.bottom()),
                );
                let seg_col = match seg_tone {
                    Some(t) => p.ink_on(t, p.plinth),
                    None => p.muted.gamma_multiply(if dark { 0.44_f32 } else { 0.50_f32 }),
                };
                painter.rect_filled(seg_rect, egui::CornerRadius::same(1), seg_col);
                sx += seg_w;
            }
        }
        x += bar_w;
    }

    // Right: hairline separator + live Mind Stream throughput readout
    if let Some(mg) = metrics_galley {
        x += 8.0_f32;
        painter.line_segment(
            [egui::pos2(x, cy - 6.0_f32), egui::pos2(x, cy + 6.0_f32)],
            Stroke::new(0.85_f32, ink.gamma_multiply(0.28_f32)),
        );
        x += 9.0_f32;
        let msz = mg.size();
        let m_col = if live_n > 0 {
            ink
        } else {
            p.ink_on(p.muted, fill)
        };
        painter.galley(egui::pos2(x, cy - msz.y * 0.5_f32), mg, m_col);
    }

    let mut resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if resp.hovered() {
        let scope_prefix = scope_work
            .map(|wid| format!("{} · ", model.work_title(wid)))
            .unwrap_or_default();
        let rate_note = if live_n > 0 && bps > 0.0_f32 && bps.is_finite() {
            format!(" · {}", stream::format_rate(bps.max(1.0_f32)))
        } else {
            String::new()
        };
        let uncertain_note = if uncertain_n > 0 {
            format!(" · Uncertain: {uncertain_n}")
        } else {
            String::new()
        };
        let quiet_note = if quiet_n > 0 {
            format!(" · Quiet: {quiet_n}")
        } else {
            String::new()
        };
        let retired_note = if retired_n > 0 {
            format!(" · Retired: {retired_n}")
        } else {
            String::new()
        };
        let mut tip = format!(
            "Ensemble Pulse · {scope_prefix}Live: {live_n}{rate_note} · Ready: {ready_n} · Waiting: {waiting_n} · Paused: {paused_n}{uncertain_note} · Stopped: {stopped_n}{quiet_note}{retired_note}"
        );
        if live_elsewhere > 0 {
            tip.push_str(&format!(
                "\nLive in other works: {live_elsewhere} (press Esc or switch scope to All works)"
            ));
        }
        if syncing {
            tip.push_str(&format!(
                "\nHistory backfill: {} of {} events loaded",
                number(hydration.loaded_events as u64),
                number(hydration.total_events as u64),
            ));
        }
        if let Some(route) = active_route_summary(model) {
            tip.push_str(&format!("\nRoute: {route}"));
        }
        if let Some(ts) = tucked_tracker {
            let token_summary = if ts.unreported_token_calls > 0 && ts.total_tokens == 0 {
                format!(
                    "tokens unknown ({} unreported)",
                    number(ts.unreported_token_calls)
                )
            } else if ts.unreported_token_calls > 0 {
                format!(
                    "{} tokens + {} unknown",
                    number(ts.total_tokens),
                    number(ts.unreported_token_calls),
                )
            } else {
                format!("{} tokens", number(ts.total_tokens))
            };
            if ts.has_actionable_quota_alert(false) {
                if ts.colab_low_cu_alert {
                    tip.push_str(&format!("\nLLM Tracker: Low Colab CU · {token_summary}"));
                } else {
                    tip.push_str(&format!("\nLLM Tracker: Quota 429 · {token_summary}"));
                }
            } else if ts.has_data {
                tip.push_str(&format!(
                    "\nLLM Tracker: {token_summary} · {} calls",
                    number(ts.calls)
                ));
            } else if ts.uncertain_calls > 0 {
                tip.push_str("\nLLM Tracker: tokens unknown");
            } else {
                tip.push_str("\nLLM Tracker: 0 tokens logged");
            }
            if ts.uncertain_calls > 0 {
                let call_word = if ts.uncertain_calls == 1 {
                    "call"
                } else {
                    "calls"
                };
                tip.push_str(&format!(
                    "\nUncertain (Lane C): {} {call_word} dispatched before crash — remote tokens & cost unknown",
                    ts.uncertain_calls,
                ));
            }
        }
        tip.push_str(if open {
            "\nClick to collapse Living Mind Stream dock"
        } else {
            "\nClick to open Living Mind Stream dock"
        });
        resp = resp.on_hover_text(tip);
    }
    resp.clicked()
}

struct RoutePillState<'a> {
    live_colab: Option<&'a ai_personas::colab_cli::runtime::ManagedColabState>,
    booting_colab: Option<&'a ai_personas::colab_cli::runtime::ManagedColabState>,
    live_local: Option<&'a ai_personas::local_llm::ManagedServerState>,
    colab_live: Option<&'a crate::desktop::llm_tracker::ColabLiveSnapshot>,
    in_flight_colab_boot: Option<&'a (
        ai_personas::colab_cli::ColabAccelerator,
        bool,
        Option<ai_personas::colab_cli::ColabProgress>,
    )>,
    colab_boot_phase_elapsed_s: Option<u64>,
    starting_colab: bool,
    stopping_colab: bool,
    viewport_w: f32,
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    s.get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &s[prefix.len()..])
}

fn format_compact_uptime(started_unix: u64) -> Option<String> {
    if started_unix == 0 {
        return None;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    let elapsed = now.saturating_sub(started_unix);
    if elapsed < 60 {
        Some("<1m".to_owned())
    } else if elapsed < 3600 {
        Some(format!("{}m", elapsed / 60))
    } else if elapsed < 86_400 {
        let h = elapsed / 3600;
        let m = (elapsed % 3600) / 60;
        if m == 0 {
            Some(format!("{h}h"))
        } else {
            Some(format!("{h}h {m}m"))
        }
    } else {
        let d = elapsed / 86_400;
        let h = (elapsed % 86_400) / 3600;
        if h == 0 {
            Some(format!("{d}d"))
        } else {
            Some(format!("{d}d {h}h"))
        }
    }
}

fn format_ctx_size(ctx_size: u32) -> Option<String> {
    if ctx_size == 0 {
        None
    } else if ctx_size >= 1024 {
        if ctx_size.is_multiple_of(1024) {
            Some(format!("{}K ctx", ctx_size / 1024))
        } else {
            Some(format!("{:.1}K ctx", f64::from(ctx_size) / 1024.0_f64))
        }
    } else {
        Some(format!("{ctx_size} ctx"))
    }
}

fn configured_route_model(model: &StageModel, route: &str) -> Option<String> {
    let mut models: Vec<&str> = model
        .personas
        .iter()
        .filter(|pr| {
            pr.provider_route == route
                || (is_colab_route(route) && is_colab_route(&pr.provider_route))
        })
        .map(|pr| pr.model.trim())
        .filter(|m| !m.is_empty())
        .collect();
    models.sort_unstable();
    models.dedup();
    match models.as_slice() {
        [only] => Some((*only).to_owned()),
        [first, rest @ ..] => Some(format!("{first} (+{})", rest.len())),
        [] => None,
    }
}

fn build_colab_live_tooltip(
    ms: &ai_personas::colab_cli::runtime::ManagedColabState,
    colab_live: Option<&crate::desktop::llm_tracker::ColabLiveSnapshot>,
) -> String {
    let mut tip = String::from("Google Colab · LIVE");
    if let Some(req_acc) = ms.requested_accelerator {
        let req_hm = ms.requested_high_mem.unwrap_or(ms.high_mem);
        if req_acc != ms.accelerator || (req_acc.supports_high_mem() && req_hm != ms.high_mem) {
            tip.push_str(&format!(" (Fallback ← {})", req_acc.short_label(req_hm)));
        }
    }

    let short = ms.accelerator.short_label(ms.high_mem);
    let gpu_name = ms
        .remote_gpu_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let vram = ms.remote_vram_gb.filter(|v| v.is_finite() && *v > 0.0_f64);
    match (gpu_name, vram) {
        (Some(name), Some(v)) => {
            tip.push_str(&format!("\nInstance: {short} ({name} · {v:.1} GB VRAM)"));
        }
        (Some(name), None) => {
            tip.push_str(&format!("\nInstance: {short} ({name})"));
        }
        (None, Some(v)) => {
            tip.push_str(&format!("\nInstance: {short} ({v:.1} GB VRAM)"));
        }
        (None, None) => {
            tip.push_str(&format!(
                "\nInstance: {}",
                ms.accelerator.display_label(ms.high_mem)
            ));
        }
    }

    let model_name = if !ms.model_id.trim().is_empty() {
        ms.model_id.trim()
    } else {
        ms.hf_repo.trim()
    };
    if !model_name.is_empty() {
        tip.push_str(&format!("\nModel: {model_name}"));
    }

    let engine_label = match ms.engine {
        ai_personas::colab_cli::ColabServingEngine::Auto => "Auto",
        ai_personas::colab_cli::ColabServingEngine::LlamaServer => "llama-server",
        ai_personas::colab_cli::ColabServingEngine::Vllm => "vLLM",
        ai_personas::colab_cli::ColabServingEngine::Sglang => "SGLang",
        ai_personas::colab_cli::ColabServingEngine::VllmTpu => "vLLM-TPU",
        ai_personas::colab_cli::ColabServingEngine::SglangJax => "SGLang-JAX",
        ai_personas::colab_cli::ColabServingEngine::Ollama => "Ollama",
    };
    let mut serving_parts = vec![engine_label.to_owned()];
    if let Some(ctx_str) = format_ctx_size(ms.ctx_size) {
        serving_parts.push(ctx_str);
    }
    let slots = ms.parallel_slots.max(1);
    let slot_word = if slots == 1 { "slot" } else { "slots" };
    serving_parts.push(format!("{slots} parallel {slot_word}"));
    tip.push_str(&format!("\nServing: {}", serving_parts.join(" · ")));

    let live_snap = colab_live.filter(|s| s.connected);
    let live_idle = live_snap.is_some_and(|s| s.active_assignments == Some(0));
    let cu_rate = if let Some(r) = live_snap
        .and_then(|s| s.consumption_rate_hourly)
        .filter(|r| r.is_finite() && (*r > 0.0_f64 || (live_idle && *r >= 0.0_f64)))
    {
        format!("{r:.2} CU/hr")
    } else if live_idle {
        "0.00 CU/hr".to_owned()
    } else {
        ms.cu_rate_hourly
            .filter(|r| r.is_finite() && *r > 0.0_f64)
            .map(|r| {
                if ms.cu_rate_is_live {
                    format!("{r:.2} CU/hr")
                } else {
                    format!("~{r:.2} CU/hr")
                }
            })
            .unwrap_or_else(|| {
                format!(
                    "~{:.2} CU/hr",
                    ms.accelerator.ref_cu_per_hour(ms.high_mem)
                )
            })
    };
    let mut compute_parts = vec![cu_rate];
    if let Some(bal) = live_snap
        .and_then(|s| s.balance_compute_units)
        .or(ms.cu_balance_snapshot)
        .filter(|b| b.is_finite())
    {
        compute_parts.push(format!("{bal:.1} CU left"));
    }
    let started = ms.vm_started_unix.filter(|&t| t > 0).unwrap_or(ms.started_unix);
    if let Some(up) = format_compact_uptime(started) {
        compute_parts.push(format!("up {up}"));
    }
    tip.push_str(&format!("\nCompute: {}", compute_parts.join(" · ")));

    let bridge_label = match ms.bridge_kind {
        ai_personas::colab_cli::ColabBridgeKind::SshTunnel => "SSH tunnel",
        ai_personas::colab_cli::ColabBridgeKind::KernelProxy => "Kernel proxy",
    };
    let session = ms.colab_session_name.trim();
    if session.is_empty() {
        tip.push_str(&format!("\nBridge: {} ({bridge_label})", ms.endpoint_base));
    } else {
        tip.push_str(&format!(
            "\nBridge: {} ({bridge_label}, session '{session}')",
            ms.endpoint_base
        ));
    }

    if let Some(note) = ms
        .fallback_note
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        tip.push_str(&format!("\nNote: {note}"));
    }

    tip.push_str("\nClick to inspect running instance, switch model, or stop VM");
    tip
}

fn build_local_live_tooltip(ls: &ai_personas::local_llm::ManagedServerState) -> String {
    let mut tip = String::from("Local LLM · LIVE");
    let accel = ls.accelerator.trim();
    if !accel.is_empty() {
        tip.push_str(&format!("\nAccelerator: {accel}"));
    }
    let model_name = if !ls.model_id.trim().is_empty() {
        ls.model_id.trim()
    } else {
        ls.hf_repo.trim()
    };
    if !model_name.is_empty() {
        tip.push_str(&format!("\nModel: {model_name}"));
    }
    let mut serving_parts = vec!["llama-server".to_owned()];
    if let Some(ctx_str) = format_ctx_size(ls.ctx_size) {
        serving_parts.push(ctx_str);
    }
    let slots = ls.parallel_slots.max(1);
    let slot_word = if slots == 1 { "slot" } else { "slots" };
    serving_parts.push(format!("{slots} parallel {slot_word}"));
    if let Some(up) = format_compact_uptime(ls.started_unix) {
        serving_parts.push(format!("up {up}"));
    }
    tip.push_str(&format!("\nServing: {}", serving_parts.join(" · ")));
    let endpoint = ls.endpoint_base.trim();
    if !endpoint.is_empty() {
        tip.push_str(&format!("\nEndpoint: {endpoint}"));
    }
    tip.push_str("\nClick to inspect running server, switch model, or stop");
    tip
}

struct ColabBootPillInfo {
    label: String,
    header_phase: String,
    active_accel: &'static str,
    is_fallback: bool,
}

fn compact_colab_accel_label(
    accel: ai_personas::colab_cli::ColabAccelerator,
    high_mem: bool,
) -> &'static str {
    use ai_personas::colab_cli::ColabAccelerator as Accel;
    let hm = high_mem && accel.supports_high_mem();
    match (accel, hm) {
        (Accel::T4, _) => "T4 16GB",
        (Accel::L4, _) => "L4 24GB",
        (Accel::G4, _) => "G4 96GB",
        (Accel::A100, false) => "A100 40GB",
        (Accel::A100, true) => "A100 80GB",
        (Accel::H100, _) => "H100 80GB",
        (Accel::TpuV5e1, _) => "TPU v5e-1",
        (Accel::TpuV6e1, _) => "TPU v6e-1",
        (Accel::Cpu, false) => "CPU 13GB",
        (Accel::Cpu, true) => "CPU 51GB",
    }
}

fn match_colab_accel_token(lower: &str) -> Option<&'static str> {
    for (needle, label) in [
        ("tpu v6e-1", "TPU v6e-1"),
        ("tpu v5e-1", "TPU v5e-1"),
        ("h100 80gb", "H100 80GB"),
        ("nvidia h100", "H100 80GB"),
        ("a100 80gb", "A100 80GB"),
        ("a100 gpu (80 gb", "A100 80GB"),
        ("a100 40gb", "A100 40GB"),
        ("a100 gpu (40 gb", "A100 40GB"),
        ("g4 96gb", "G4 96GB"),
        ("g4 gpu", "G4 96GB"),
        ("l4 24gb", "L4 24GB"),
        ("l4 gpu", "L4 24GB"),
        ("t4 16gb", "T4 16GB"),
        ("t4 gpu", "T4 16GB"),
        ("cpu 51gb", "CPU 51GB"),
        ("cpu high-ram", "CPU 51GB"),
        ("cpu 13gb", "CPU 13GB"),
        ("cpu standard", "CPU 13GB"),
    ] {
        if lower.contains(needle) {
            return Some(label);
        }
    }
    None
}

/// Extract the active Colab accelerator referenced in a live progress message (including
/// fallback accelerators that differ from the originally requested accelerator).
fn detect_colab_progress_accel(message: &str) -> Option<&'static str> {
    let lower = message.to_ascii_lowercase();
    if let Some((_, tail)) = lower.rsplit_once(" on ") {
        if let Some(accel) = match_colab_accel_token(tail) {
            return Some(accel);
        }
    }
    if let Some(idx) = lower.rfind("retrying ") {
        if let Some(accel) = match_colab_accel_token(&lower[idx..]) {
            return Some(accel);
        }
    }
    if lower.contains(" upgrade") {
        if let Some(idx) = lower.rfind(" after ") {
            if let Some(accel) = match_colab_accel_token(&lower[idx..]) {
                return Some(accel);
            }
        }
    }
    let trimmed = lower
        .split("(replaced")
        .next()
        .unwrap_or(&lower)
        .split("(keeping active")
        .next()
        .unwrap_or(&lower);
    match_colab_accel_token(trimmed)
}

fn take_ascii_digits(s: &str) -> Option<(&str, &str)> {
    let n = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    (n > 0).then(|| s.split_at(n))
}

fn is_timer_token_boundary(s: &str) -> bool {
    s.chars().next().is_none_or(|c| !c.is_alphanumeric())
}

fn parse_colab_paren_timer(inner: &str) -> Option<String> {
    let trimmed = inner.trim();
    if let Some((num, rest)) = take_ascii_digits(trimmed) {
        if let Some(after_s) = rest.strip_prefix('s') {
            if is_timer_token_boundary(after_s) {
                let after_ws = after_s.trim_start();
                if let Some(after_slash) = after_ws.strip_prefix('/') {
                    let after_slash = after_slash.trim_start();
                    if let Some((budget, tail)) = take_ascii_digits(after_slash) {
                        if let Some(after_bs) = tail.strip_prefix('s') {
                            if is_timer_token_boundary(after_bs) {
                                return Some(format!("({num}s/{budget}s)"));
                            }
                        }
                    }
                }
                return Some(format!("({num}s)"));
            }
        }
        if let Some(after_m) = rest.strip_prefix('m') {
            if is_timer_token_boundary(after_m) {
                let after_ws = after_m.trim_start();
                if let Some((sub_s, tail)) = take_ascii_digits(after_ws) {
                    if let Some(after_sub_s) = tail.strip_prefix('s') {
                        if is_timer_token_boundary(after_sub_s) {
                            return Some(format!("({num}m{sub_s}s)"));
                        }
                    }
                }
                if after_ws.is_empty() || after_ws.starts_with("elapsed") {
                    return Some(format!("({num}m)"));
                }
            }
        }
    }
    if let Some(rest) = strip_prefix_ci(trimmed, "attempt ") {
        let rest = rest.trim_start();
        if let Some((cur, after_cur)) = take_ascii_digits(rest) {
            if let Some(after_slash) = after_cur.trim_start().strip_prefix('/') {
                if let Some((total, tail)) = take_ascii_digits(after_slash.trim_start()) {
                    if is_timer_token_boundary(tail) {
                        return Some(format!("({cur}/{total})"));
                    }
                }
            }
        }
    }
    None
}

/// Extract a compact live timer/budget/attempt badge (e.g. `(647s)`, `(20s/150s)`, `(2/3)`)
/// from a `ColabProgress.message` without confusing memory sizes like `(31GB)` or `(135M)`.
fn extract_colab_progress_timer(message: &str) -> Option<String> {
    let mut search_end = message.len();
    while let Some(close_idx) = message[..search_end].rfind(')') {
        if let Some(open_idx) = message[..close_idx].rfind('(') {
            let inner = &message[open_idx + 1..close_idx];
            if let Some(timer) = parse_colab_paren_timer(inner) {
                return Some(timer);
            }
            search_end = open_idx;
        } else {
            break;
        }
    }
    let lower = message.to_ascii_lowercase();
    if let Some(pos) = lower.rfind("after ") {
        let rest = &lower[pos + "after ".len()..];
        if let Some((secs, after_digits)) = take_ascii_digits(rest) {
            if let Some(tail) = after_digits.strip_prefix('s') {
                if is_timer_token_boundary(tail) {
                    return Some(format!("({secs}s)"));
                }
            }
        }
    }
    None
}

fn clip_plain_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_owned();
    }
    if max_chars == 1 {
        return "…".to_owned();
    }
    let keep = max_chars - 1;
    let byte_end = text
        .char_indices()
        .nth(keep)
        .map(|(i, _)| i)
        .unwrap_or(text.len());
    let mut head = text[..byte_end].trim_end_matches([' ', '·', '.', '…', '-', '(']);
    if let Some(next_ch) = text[byte_end..].chars().next() {
        if next_ch.is_alphanumeric() {
            if let Some(sp) = head.rfind(' ') {
                let tail_chars = head[sp..].chars().count();
                if sp > 8 && tail_chars <= 8 {
                    head = head[..sp].trim_end_matches([' ', '·', '.', '…', '-', '(']);
                }
            }
        }
    }
    format!("{head}…")
}

/// Clip a Colab progress pill label to `max_chars` while always preserving any trailing
/// live timer/counter suffix (e.g. `(647s)` or `(40s/150s)`) intact at the end.
fn clip_colab_progress_pill_label(body: &str, suffix: Option<&str>, max_chars: usize) -> String {
    let body = body.trim();
    let Some(suf) = suffix.map(str::trim).filter(|s| !s.is_empty()) else {
        return clip_plain_chars(body, max_chars);
    };
    let full_len = body.chars().count() + 1 + suf.chars().count();
    if full_len <= max_chars {
        return format!("{body} {suf}");
    }
    let tail_len = 1 + suf.chars().count();
    if max_chars <= tail_len + 2 {
        return clip_plain_chars(suf, max_chars);
    }
    let head_budget = max_chars - tail_len;
    let clipped_body = clip_plain_chars(body, head_budget);
    format!("{clipped_body} {suf}")
}

fn sanitize_colab_tooltip_detail(detail: &str, max_chars: usize) -> String {
    let mut compact = String::new();
    for line in detail.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !compact.is_empty() {
            compact.push_str(" · ");
        }
        let mut prev_ws = false;
        for ch in trimmed.chars() {
            if ch.is_whitespace() {
                if !prev_ws {
                    compact.push(' ');
                    prev_ws = true;
                }
            } else {
                compact.push(ch);
                prev_ws = false;
            }
        }
    }
    clip_plain_chars(&compact, max_chars)
}

fn strip_trailing_timer_paren(msg: &str) -> &str {
    let trimmed = msg.trim_end();
    if let Some(without_close) = trimmed.strip_suffix(')') {
        if let Some(open_idx) = without_close.rfind('(') {
            if parse_colab_paren_timer(&without_close[open_idx + 1..]).is_some() {
                return trimmed[..open_idx].trim_end_matches([' ', '.', '…']);
            }
        }
    }
    trimmed.trim_end_matches([' ', '.', '…'])
}

fn concise_colab_boot_accel(
    accel: ai_personas::colab_cli::ColabAccelerator,
    high_mem: bool,
) -> &'static str {
    use ai_personas::colab_cli::ColabAccelerator as Accel;
    let hm = high_mem && accel.supports_high_mem();
    match (accel, hm) {
        (Accel::T4, false) => "T4",
        (Accel::T4, true) => "T4 High-RAM",
        (Accel::L4, _) => "L4",
        (Accel::G4, _) => "G4",
        (Accel::A100, false) => "A100 40GB",
        (Accel::A100, true) => "A100 80GB",
        (Accel::H100, _) => "H100",
        (Accel::TpuV5e1, _) => "TPU v5e-1",
        (Accel::TpuV6e1, _) => "TPU v6e-1",
        (Accel::Cpu, false) => "CPU",
        (Accel::Cpu, true) => "CPU High-RAM",
    }
}

fn concise_colab_accel_from_detected(
    detected: &'static str,
    requested_accel: ai_personas::colab_cli::ColabAccelerator,
    requested_high_mem: bool,
    msg_lower: &str,
    boot_ms: Option<&ai_personas::colab_cli::runtime::ManagedColabState>,
) -> &'static str {
    let t4_high_mem = msg_lower.contains("high-ram")
        || boot_ms.is_some_and(|ms| {
            ms.accelerator == ai_personas::colab_cli::ColabAccelerator::T4 && ms.high_mem
        })
        || (requested_accel == ai_personas::colab_cli::ColabAccelerator::T4
            && requested_high_mem);
    match detected {
        "T4 16GB" => {
            if t4_high_mem {
                "T4 High-RAM"
            } else {
                "T4"
            }
        }
        "L4 24GB" => "L4",
        "G4 96GB" => "G4",
        "H100 80GB" => "H100",
        "CPU 13GB" => "CPU",
        "CPU 51GB" => "CPU High-RAM",
        other => other,
    }
}

fn extract_colab_progress_model(msg: &str) -> Option<String> {
    let trimmed = msg.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let after_verb = if let Some(idx) = lower.find("loading ") {
        &trimmed[idx + "loading ".len()..]
    } else if let Some(idx) = lower.find("downloading ") {
        &trimmed[idx + "downloading ".len()..]
    } else if let Some(idx) = lower.find("compiling ") {
        &trimmed[idx + "compiling ".len()..]
    } else {
        return None;
    };
    let candidate = after_verb
        .split(" (")
        .next()
        .unwrap_or(after_verb)
        .split(" with ")
        .next()
        .unwrap_or(after_verb)
        .split(" on ")
        .next()
        .unwrap_or(after_verb)
        .trim()
        .trim_end_matches(['.', '…', ',', ':']);
    let cand_l = candidate.to_ascii_lowercase();
    if candidate.is_empty()
        || matches!(
            cand_l.as_str(),
            "weights" | "model" | "runtime" | "server" | "xla" | "xla graphs"
        )
    {
        return None;
    }
    Some(design::short_model_badge(candidate))
}

fn resolve_colab_boot_model_short(
    boot_ms: Option<&ai_personas::colab_cli::runtime::ManagedColabState>,
    progress: Option<&ai_personas::colab_cli::ColabProgress>,
    configured_model: Option<&str>,
) -> Option<String> {
    if let Some(id) = boot_ms
        .map(|ms| ms.model_id.trim())
        .filter(|s| !s.is_empty())
    {
        return Some(design::short_model_badge(id));
    }
    if let Some(m) = progress.and_then(|p| extract_colab_progress_model(&p.message)) {
        return Some(m);
    }
    configured_model
        .map(|raw| raw.split(" (+").next().unwrap_or(raw).trim())
        .filter(|s| !s.is_empty())
        .map(design::short_model_badge)
}

fn format_granular_colab_stage(raw_stage: &str, model_short: Option<&str>) -> String {
    let cleaned = raw_stage
        .trim()
        .trim_end_matches(['.', '…', ' ']);
    if cleaned.is_empty() {
        return model_short
            .map(|m| format!("Loading {m}"))
            .unwrap_or_else(|| "Loading".to_owned());
    }
    let low = cleaned.to_ascii_lowercase();
    if let Some(m) = model_short.filter(|s| !s.is_empty()) {
        if low.contains(&m.to_ascii_lowercase()) {
            return cleaned.to_owned();
        }
        return match low.as_str() {
            "downloading" | "downloading model" | "downloading weights" | "pre-downloading" => {
                format!("Downloading {m}")
            }
            "loading" | "loading weights" | "loading model" | "starting server" => {
                format!("Loading {m}")
            }
            "xla compiling" | "compiling xla" | "xla compilation" | "compiling" => {
                format!("XLA compiling {m}")
            }
            _ => cleaned.to_owned(),
        };
    }
    cleaned.to_owned()
}

#[allow(clippy::too_many_arguments)]
fn format_colab_boot_pill_info(
    requested_accel: ai_personas::colab_cli::ColabAccelerator,
    requested_high_mem: bool,
    progress: Option<&ai_personas::colab_cli::ColabProgress>,
    boot_ms: Option<&ai_personas::colab_cli::runtime::ManagedColabState>,
    configured_model: Option<&str>,
    phase_elapsed_s: Option<u64>,
    compact: bool,
    max_chars: usize,
) -> ColabBootPillInfo {
    let requested_compact = compact_colab_accel_label(requested_accel, requested_high_mem);
    let model_short = resolve_colab_boot_model_short(boot_ms, progress, configured_model);
    let ms_stage = boot_ms
        .and_then(|ms| ms.bootstrap_stage.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let ms_concise_accel = boot_ms.map(|ms| concise_colab_boot_accel(ms.accelerator, ms.high_mem));
    let requested_concise =
        ms_concise_accel.unwrap_or_else(|| concise_colab_boot_accel(requested_accel, requested_high_mem));

    let Some(prog) = progress else {
        let suffix = phase_elapsed_s.filter(|&s| s >= 1).map(|s| format!("({s}s)"));
        if let Some(stage_txt) = ms_stage {
            let phrase = format_granular_colab_stage(stage_txt, model_short.as_deref());
            let body = if suffix.is_some() {
                format!("Colab · {phrase} · {requested_concise}")
            } else {
                format!("Colab · {phrase} · {requested_concise}…")
            };
            return ColabBootPillInfo {
                label: clip_colab_progress_pill_label(&body, suffix.as_deref(), max_chars),
                header_phase: format!("{phrase} on {requested_concise}"),
                active_accel: requested_compact,
                is_fallback: false,
            };
        }
        let verb = if compact { "Booting" } else { "Provisioning" };
        let body = if suffix.is_some() {
            format!("Colab · {verb} {requested_concise}")
        } else {
            format!("Colab · {verb} {requested_concise}…")
        };
        return ColabBootPillInfo {
            label: clip_colab_progress_pill_label(&body, suffix.as_deref(), max_chars),
            header_phase: format!("Provisioning {requested_concise}"),
            active_accel: requested_compact,
            is_fallback: false,
        };
    };

    let stage_l = prog.stage.trim().to_ascii_lowercase();
    let msg = prog.message.trim();
    let msg_l = msg.to_ascii_lowercase();
    let detail_l = prog
        .detail
        .as_deref()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    let detected_accel = detect_colab_progress_accel(msg);
    let active_accel = detected_accel.unwrap_or(requested_compact);
    let concise_accel = if let Some(det) = detected_accel {
        concise_colab_accel_from_detected(
            det,
            requested_accel,
            requested_high_mem,
            &msg_l,
            boot_ms,
        )
    } else {
        requested_concise
    };
    let is_fallback = stage_l.contains("fallback")
        || (stage_l == "model_resolve" && msg_l.contains("fallback"));
    let msg_timer = extract_colab_progress_timer(msg);
    let suffix = if stage_l == "ready" {
        None
    } else {
        msg_timer.or_else(|| phase_elapsed_s.filter(|&s| s >= 1).map(|s| format!("({s}s)")))
    };

    let (pill_phase, header_phase): (String, String) = match stage_l.as_str() {
        "auth" => ("Auth check".to_owned(), "Checking Colab CLI & auth".to_owned()),
        "usage" => ("Checking CU".to_owned(), "Checking Colab CU balance".to_owned()),
        "model_resolve" => {
            if msg_l.contains("fallback") {
                (
                    format!("Fallback {concise_accel}"),
                    format!("Selecting model for fallback {concise_accel}"),
                )
            } else {
                ("Resolving model".to_owned(), "Resolving model metadata".to_owned())
            }
        }
        "session_fallback" => {
            if msg_l.contains("trying fallback accelerators") || msg_l.contains("unavailable") {
                (
                    "Trying fallback".to_owned(),
                    "Trying fallback accelerators".to_owned(),
                )
            } else if msg_l.contains("assigned") || msg_l.contains("attaching") {
                (
                    format!("Attaching {concise_accel}"),
                    format!("Attaching fallback {concise_accel}"),
                )
            } else {
                (
                    format!("Fallback {concise_accel}"),
                    format!("Fallback {concise_accel}"),
                )
            }
        }
        "session" => {
            if msg_l.contains("checking google colab sessions") {
                ("Checking sessions".to_owned(), "Checking Colab sessions".to_owned())
            } else if msg_l.contains("reusing active") {
                (
                    format!("Reusing {concise_accel}"),
                    format!("Reusing {concise_accel}"),
                )
            } else if msg_l.contains("attaching")
                || msg_l.contains("attached")
                || msg_l.contains("adopted")
                || msg_l.contains("assigned")
            {
                (
                    format!("Attaching {concise_accel}"),
                    format!("Attaching {concise_accel}"),
                )
            } else if msg_l.contains("stopping previous") || msg_l.contains("stopping inactive") {
                (
                    format!("Switching {concise_accel}"),
                    format!("Switching to {concise_accel}"),
                )
            } else if msg_l.contains("probing") {
                (
                    format!("Probing {concise_accel}"),
                    format!("Probing {concise_accel}"),
                )
            } else if msg_l.contains("provisioned") {
                (
                    format!("Assigned {concise_accel}"),
                    format!("Provisioned {concise_accel}"),
                )
            } else {
                let verb = if compact { "Booting" } else { "Provisioning" };
                (
                    format!("{verb} {concise_accel}"),
                    format!("Provisioning {concise_accel}"),
                )
            }
        }
        "remote_probe" => (
            format!("Probing {concise_accel}"),
            format!("Probing {concise_accel}"),
        ),
        "tpu_prepare" => ("Resetting TPU".to_owned(), "Resetting TPU kernel".to_owned()),
        "remote_bootstrap" => {
            let ms_bootstrap_stage =
                ms_stage.filter(|s| !s.eq_ignore_ascii_case("provisioning vm"));
            let phrase = if let Some(stage_txt) = ms_bootstrap_stage {
                format_granular_colab_stage(stage_txt, model_short.as_deref())
            } else if detail_l.contains("xla")
                || detail_l.contains("compil")
                || msg_l.contains("xla")
            {
                model_short
                    .as_deref()
                    .map(|m| format!("XLA compiling {m}"))
                    .unwrap_or_else(|| "XLA compiling".to_owned())
            } else if detail_l.starts_with("downloading ")
                || detail_l.starts_with("pre-downloading ")
                || detail_l.contains("downloading ")
            {
                model_short
                    .as_deref()
                    .map(|m| format!("Downloading {m}"))
                    .unwrap_or_else(|| "Downloading".to_owned())
            } else if detail_l.starts_with("installing ") {
                if detail_l.contains("vllm") {
                    "Installing vLLM".to_owned()
                } else if detail_l.contains("sglang") {
                    "Installing SGLang".to_owned()
                } else if detail_l.contains("llama") {
                    "Installing llama.cpp".to_owned()
                } else if detail_l.contains("ollama") {
                    "Installing Ollama".to_owned()
                } else {
                    "Installing runtime".to_owned()
                }
            } else {
                model_short
                    .as_deref()
                    .map(|m| format!("Loading {m}"))
                    .unwrap_or_else(|| "Loading".to_owned())
            };
            (
                format!("{phrase} · {concise_accel}"),
                format!("{phrase} on {concise_accel}"),
            )
        }
        "remote_ready" => {
            if msg_l.contains("re-attaching") {
                ("Re-attaching".to_owned(), "Re-attaching local bridge".to_owned())
            } else {
                ("Server ready".to_owned(), "Remote server ready".to_owned())
            }
        }
        "bridge_reused" => ("Bridge ready".to_owned(), "Reused live bridge".to_owned()),
        "bridge_ssh" => ("Opening tunnel".to_owned(), "Opening SSH tunnel".to_owned()),
        "bridge_fallback" => (
            "Proxy fallback".to_owned(),
            "Falling back to kernel proxy".to_owned(),
        ),
        "bridge_proxy" => ("Opening proxy".to_owned(), "Opening kernel proxy".to_owned()),
        "bridge_verify" => ("Verifying bridge".to_owned(), "Verifying Colab bridge".to_owned()),
        "ready" => ("Ready".to_owned(), "Colab ready".to_owned()),
        _ => {
            if let Some(stage_txt) = ms_stage {
                let phrase = format_granular_colab_stage(stage_txt, model_short.as_deref());
                (
                    format!("{phrase} · {concise_accel}"),
                    format!("{phrase} on {concise_accel}"),
                )
            } else {
                let cleaned = strip_trailing_timer_paren(msg);
                if !cleaned.is_empty() {
                    (cleaned.to_owned(), format!("Provisioning {concise_accel}"))
                } else {
                    let verb = if compact { "Booting" } else { "Provisioning" };
                    (
                        format!("{verb} {concise_accel}"),
                        format!("Provisioning {concise_accel}"),
                    )
                }
            }
        }
    };

    let body = if suffix.is_none() && stage_l != "ready" && !pill_phase.ends_with('…') {
        format!("Colab · {pill_phase}…")
    } else {
        format!("Colab · {pill_phase}")
    };
    ColabBootPillInfo {
        label: clip_colab_progress_pill_label(&body, suffix.as_deref(), max_chars),
        header_phase,
        active_accel,
        is_fallback,
    }
}

fn build_colab_boot_tooltip(
    requested_accel: ai_personas::colab_cli::ColabAccelerator,
    requested_high_mem: bool,
    progress: Option<&ai_personas::colab_cli::ColabProgress>,
    boot_ms: Option<&ai_personas::colab_cli::runtime::ManagedColabState>,
    phase_elapsed_s: Option<u64>,
    configured_model: Option<&str>,
) -> String {
    let info = format_colab_boot_pill_info(
        requested_accel,
        requested_high_mem,
        progress,
        boot_ms,
        configured_model,
        phase_elapsed_s,
        false,
        54,
    );
    let pct_suffix = progress
        .and_then(|p| p.pct)
        .filter(|pct| pct.is_finite())
        .map(|pct| format!(" ({:.0}%)", pct.clamp(0.0_f32, 1.0_f32) * 100.0_f32));
    let mut tip = match pct_suffix {
        Some(pct) => format!("Google Colab · {}{pct}", info.header_phase),
        None => format!("Google Colab · {}…", info.header_phase),
    };
    let requested_compact = compact_colab_accel_label(requested_accel, requested_high_mem);
    if info.active_accel != requested_compact {
        tip.push_str(&format!(
            "\nRequested accelerator: {}",
            requested_accel.short_label(requested_high_mem)
        ));
    }
    if let Some(model_name) = boot_ms
        .map(|ms| ms.model_id.trim())
        .filter(|s| !s.is_empty())
        .or_else(|| configured_model.map(str::trim).filter(|s| !s.is_empty()))
    {
        tip.push_str(&format!("\nModel: {model_name}"));
    }
    if let Some(stage_txt) = boot_ms
        .and_then(|ms| ms.bootstrap_stage.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        tip.push_str(&format!("\nBootstrap stage: {stage_txt}"));
    }
    if let Some(prog) = progress {
        let msg = prog.message.trim();
        if !msg.is_empty() {
            tip.push_str(&format!("\n{msg}"));
        }
        if let Some(detail) = prog
            .detail
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != msg)
        {
            let clean = sanitize_colab_tooltip_detail(detail, 220);
            if !clean.is_empty() {
                tip.push_str(&format!("\nDetail: {clean}"));
            }
        }
        let stage = prog.stage.trim();
        let has_msg_timer = extract_colab_progress_timer(msg).is_some();
        if !stage.is_empty() {
            if !has_msg_timer {
                if let Some(elapsed) = phase_elapsed_s.filter(|&s| s >= 1) {
                    tip.push_str(&format!("\nStage: {stage} · {elapsed}s elapsed"));
                } else {
                    tip.push_str(&format!("\nStage: {stage}"));
                }
            } else {
                tip.push_str(&format!("\nStage: {stage}"));
            }
        }
    } else {
        tip.push_str("\nProvisioning remote runtime and loopback bridge in the background.");
        if let Some(elapsed) = phase_elapsed_s.filter(|&s| s >= 1) {
            tip.push_str(&format!("\nElapsed: {elapsed}s"));
        }
    }
    tip.push_str("\nClick to inspect startup progress in Connection Settings");
    tip
}

fn build_colab_starting_tooltip(
    boot_ms: Option<&ai_personas::colab_cli::runtime::ManagedColabState>,
    phase_elapsed_s: Option<u64>,
    configured_model: Option<&str>,
) -> String {
    let mut tip = String::from("Google Colab · Starting…");
    if let Some(cfg_model) = boot_ms
        .map(|ms| ms.model_id.trim())
        .filter(|s| !s.is_empty())
        .or_else(|| configured_model.map(str::trim).filter(|s| !s.is_empty()))
    {
        tip.push_str(&format!("\nTarget model: {cfg_model}"));
    }
    if let Some(stage_txt) = boot_ms
        .and_then(|ms| ms.bootstrap_stage.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        tip.push_str(&format!("\nBootstrap stage: {stage_txt}"));
    }
    tip.push_str("\nProvisioning remote runtime and loopback bridge.");
    if let Some(elapsed) = phase_elapsed_s.filter(|&s| s >= 1) {
        tip.push_str(&format!("\nElapsed: {elapsed}s"));
    }
    tip.push_str("\nClick to inspect startup progress in Connection Settings");
    tip
}

/// Whether the topbar should keep requesting 1 Hz repaints for a bootstrapping Colab VM.
/// Must be false once the workspace leaves the Colab route so idle settles cleanly to 0.0 Hz.
fn colab_idle_repaint_needed(
    featured_route_is_colab: Option<bool>,
    live_colab_status: Option<&str>,
) -> bool {
    featured_route_is_colab == Some(true)
        && live_colab_status.is_some_and(|st| st.eq_ignore_ascii_case("bootstrapping"))
}

/// Rank active (or non-retired) persona models by count for the topbar primary-model pill.
fn ranked_primary_models<'a>(
    model: &'a StageModel,
    scope_work: Option<&str>,
) -> Vec<(&'a str, usize, &'a str)> {
    let scoped = model.personas_for_scope(scope_work);
    let pool: Vec<&model::PersonaNow> = if scoped.is_empty() {
        model.personas.iter().collect()
    } else {
        scoped
    };
    let active_models: Vec<(&str, &str)> = pool
        .iter()
        .filter(|pr| pr.state.is_live())
        .filter_map(|pr| {
            let raw = pr
                .active_call_model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    let m = pr.model.trim();
                    (!m.is_empty()).then_some(m)
                })?;
            Some((raw, pr.provider_route.trim()))
        })
        .collect();
    let source: Vec<(&str, &str)> = if !active_models.is_empty() {
        active_models
    } else {
        pool.iter()
            .filter(|pr| pr.state != model::NowState::Retired)
            .filter_map(|pr| {
                let raw = pr
                    .active_call_model
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        let m = pr.model.trim();
                        (!m.is_empty()).then_some(m)
                    })?;
                Some((raw, pr.provider_route.trim()))
            })
            .collect()
    };
    if source.is_empty() {
        return Vec::new();
    }
    let mut counts: BTreeMap<&str, (usize, &str)> = BTreeMap::new();
    for (raw, route) in source {
        let entry = counts.entry(raw).or_insert((0, route));
        entry.0 += 1;
        if entry.1.is_empty() && !route.is_empty() {
            entry.1 = route;
        }
    }
    let mut ranked: Vec<(&str, usize, &str)> = counts
        .into_iter()
        .map(|(raw, (n, route))| (raw, n, route))
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    ranked
}

/// Compute only the workspace's compact primary persona model badge (tooltip is built lazily on hover).
fn primary_model_pill_label(model: &StageModel, scope_work: Option<&str>) -> Option<String> {
    let ranked = ranked_primary_models(model, scope_work);
    let first = ranked.first()?;
    let first_badge = design::short_model_badge(first.0);
    if first_badge.is_empty() {
        return None;
    }
    if ranked.len() > 1 {
        Some(format!("{first_badge} +{}", ranked.len() - 1))
    } else {
        Some(first_badge)
    }
}

/// Build the full multi-line breakdown tooltip for the primary persona model pill lazily on hover.
fn primary_model_pill_tooltip(model: &StageModel, scope_work: Option<&str>) -> String {
    let ranked = ranked_primary_models(model, scope_work);
    let mut tip = if ranked.len() > 1 {
        String::from("Primary Persona Models")
    } else {
        String::from("Primary Persona Model")
    };
    for (raw, n, route) in &ranked {
        let p_word = if *n == 1 { "persona" } else { "personas" };
        if route.is_empty() {
            tip.push_str(&format!("\n• {raw} ({n} {p_word})"));
        } else {
            tip.push_str(&format!(
                "\n• {raw} · {} ({n} {p_word})",
                route_display_label(route)
            ));
        }
    }
    tip.push_str("\nClick to open Workspace & model settings");
    tip
}

/// Clean, compact primary model pill in the topbar status strip.
fn paint_primary_model_pill(
    ui: &mut Ui,
    short_label: &str,
    model: &StageModel,
    scope_work: Option<&str>,
    max_w: f32,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let chrome_w = 18.0_f32;
    let max_text_w = (max_w - chrome_w).max(24.0_f32);
    let font_sz = theme::CAPTION_TEXT.max(10.5_f32);
    let galley = egui::WidgetText::from(
        RichText::new(short_label)
            .monospace()
            .size(font_sz)
            .color(Color32::PLACEHOLDER),
    )
    .into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        max_text_w,
        egui::FontSelection::Default,
    );
    let gsz = galley.size();
    let pill_w = (chrome_w + gsz.x.min(max_text_w)).ceil().min(max_w);
    let pill_h = 26.0_f32;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(pill_w, pill_h), egui::Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            true,
            format!("Primary model {short_label}"),
        )
    });
    let hovered = resp.hovered() || resp.has_focus();
    let fill = if hovered {
        p.hover
    } else if dark {
        p.field
    } else {
        p.field.lerp_to_gamma(p.panel, 0.35_f32)
    };
    let ink = if hovered { p.text } else { p.muted };
    let border = if resp.has_focus() {
        p.accent
    } else if hovered {
        p.border.lerp_to_gamma(p.accent, 0.35_f32)
    } else {
        p.border
    };
    let painter = ui.painter();
    painter.rect(
        rect,
        egui::CornerRadius::same(13),
        fill,
        Stroke::new(0.85_f32, border),
        egui::StrokeKind::Inside,
    );
    let text_clip = egui::Rect::from_min_max(
        egui::pos2(rect.left() + 8.0_f32, rect.top()),
        egui::pos2((rect.right() - 8.0_f32).max(rect.left() + 8.0_f32), rect.bottom()),
    );
    painter
        .with_clip_rect(text_clip.intersect(ui.clip_rect()))
        .galley(
            egui::pos2(
                rect.center().x - gsz.x.min(max_text_w) * 0.5_f32,
                rect.center().y - gsz.y * 0.5_f32,
            ),
            galley,
            ink,
        );
    let mut resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if resp.hovered() {
        resp = resp.on_hover_text(primary_model_pill_tooltip(model, scope_work));
    }
    resp.clicked()
}

/// Crisp teal live ACP workcells pill shown whenever `!model.active_workcells.is_empty()`.
fn paint_live_acp_pill(
    ui: &mut Ui,
    model: &StageModel,
    max_w: f32,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let count = model.active_workcells.len();
    if count == 0 || max_w < 64.0_f32 {
        return false;
    }
    let candidates: Vec<String> = if count == 1 {
        let wc = &model.active_workcells[0];
        let mut out = vec![wc.badge_label()];
        if let Some(m) = wc.display_model().filter(|s| !s.trim().is_empty()) {
            out.push(format!("ACP · {}", design::short_model_badge(m)));
        } else if !wc.surface_label.trim().is_empty() {
            out.push(format!("ACP · {}", wc.surface_label.trim()));
        }
        out.push("1 ACP live".to_owned());
        out
    } else {
        vec![format!("{count} ACP live"), format!("{count} ACP")]
    };

    let dot_zone = 12.0_f32;
    let chrome_w = dot_zone + 15.0_f32;
    let font_sz = theme::SMALL_TEXT.min(11.5_f32);
    let mut chosen: Option<(String, Arc<egui::Galley>)> = None;
    for cand in &candidates {
        let g = egui::WidgetText::from(
            design::semibold(cand.as_str(), font_sz).color(Color32::PLACEHOLDER),
        )
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        );
        if g.size().x + chrome_w <= max_w {
            chosen = Some((cand.clone(), g));
            break;
        }
    }
    let (display_label, galley) = chosen.unwrap_or_else(|| {
        let fallback = candidates
            .last()
            .cloned()
            .unwrap_or_else(|| format!("{count} ACP live"));
        let g = egui::WidgetText::from(
            design::semibold(fallback.as_str(), font_sz).color(Color32::PLACEHOLDER),
        )
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            (max_w - chrome_w).max(24.0_f32),
            egui::FontSelection::Default,
        );
        (fallback, g)
    });
    let gsz = galley.size();
    let pill_w = (chrome_w + gsz.x).ceil().min(max_w);
    let pill_h = 26.0_f32;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(pill_w, pill_h), egui::Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, display_label.clone())
    });
    let hovered = resp.hovered() || resp.has_focus();
    let mix = if hovered {
        if dark { 0.24_f32 } else { 0.16_f32 }
    } else if dark {
        0.16_f32
    } else {
        0.10_f32
    };
    let fill = p.panel.lerp_to_gamma(p.teal, mix);
    let ink = p.ink_on(p.teal, fill);
    let border = if resp.has_focus() {
        p.accent
    } else {
        ink.gamma_multiply(if hovered { 0.70_f32 } else { 0.48_f32 })
    };
    let painter = ui.painter();
    painter.rect(
        rect,
        egui::CornerRadius::same(13),
        fill,
        Stroke::new(if hovered { 1.0_f32 } else { 0.85_f32 }, border),
        egui::StrokeKind::Inside,
    );
    if rect.width() > 26.0_f32 {
        painter.line_segment(
            [
                egui::pos2(rect.left() + 11.0_f32, rect.top() + 1.0_f32),
                egui::pos2(rect.right() - 11.0_f32, rect.top() + 1.0_f32),
            ],
            Stroke::new(0.85_f32, p.specular),
        );
    }
    let cy = rect.center().y;
    let dot_c = egui::pos2(rect.left() + 10.0_f32, cy);
    let phase = 0.45_f32
        + 0.55_f32 * design::organic_breath(ui.input(|i| i.time), 2.8_f64, 0.0_f64);
    painter.circle_filled(dot_c, 4.6_f32, ink.gamma_multiply(0.28_f32 * phase));
    painter.circle_filled(dot_c, 2.5_f32, ink);
    let text_clip = egui::Rect::from_min_max(
        egui::pos2(rect.left() + 7.5_f32 + dot_zone, rect.top()),
        egui::pos2(
            (rect.right() - 6.0_f32).max(rect.left() + 7.5_f32 + dot_zone),
            rect.bottom(),
        ),
    );
    painter
        .with_clip_rect(text_clip.intersect(ui.clip_rect()))
        .galley(
            egui::pos2(rect.left() + 7.5_f32 + dot_zone, cy - gsz.y * 0.5_f32),
            galley,
            ink,
        );

    let mut resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if resp.hovered() {
        let mut tip = if count == 1 {
            String::from("Live ACP Workcell")
        } else {
            format!("{count} Live ACP Workcells")
        };
        for wc in &model.active_workcells {
            let persona_lbl = if wc.actor.trim().is_empty() {
                "Persona"
            } else {
                model.label(&wc.actor)
            };
            let surface = if wc.surface_label.trim().is_empty() {
                "ACP"
            } else {
                wc.surface_label.trim()
            };
            let resolved = match (
                wc.model_name.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                wc.model_id.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            ) {
                (Some(name), Some(id)) if !name.eq_ignore_ascii_case(id) => {
                    format!("{name} ({id})")
                }
                (Some(name), _) => name.to_owned(),
                (None, Some(id)) => id.to_owned(),
                (None, None) => wc
                    .display_model()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("resolving model…")
                    .to_owned(),
            };
            tip.push_str(&format!(
                "\n• {persona_lbl} — {surface} · {resolved} ({})",
                wc.status
            ));
        }
        tip.push_str("\nClick to open Live Mind Stream");
        resp = resp.on_hover_text(tip);
    }
    resp.clicked()
}

/// Dynamic current-instance pill for Google Colab and Local LLM workspaces, reflecting
/// live accelerator + model status, starting/stopping transitions, or stopped state.
/// Returns `(clicked, showed_model_badge)`.
fn paint_route_pill(
    ui: &mut Ui,
    route: &str,
    model: &StageModel,
    state: &RoutePillState<'_>,
    p: theme::Palette,
    dark: bool,
) -> (bool, bool) {
    let is_colab = is_colab_route(route);
    let avail_w = ui.available_width();
    let wide = state.viewport_w >= 1180.0_f32 && avail_w >= 210.0_f32;
    let boot_max_chars = if wide {
        54
    } else if avail_w >= 240.0_f32 {
        42
    } else {
        30
    };
    let configured_model = configured_route_model(model, route);
    let boot_ms = state.booting_colab.or(state.live_colab);
    let in_flight_boot = is_colab.then_some(state.in_flight_colab_boot).flatten();
    let (display_label, tone, dot_hollow, dot_pulsing, showed_model) = if is_colab {
        if let Some((accel_kind, high_mem, progress)) = in_flight_boot {
            let info = format_colab_boot_pill_info(
                *accel_kind,
                *high_mem,
                progress.as_ref(),
                boot_ms,
                configured_model.as_deref(),
                state.colab_boot_phase_elapsed_s,
                !wide,
                boot_max_chars,
            );
            let tone = if info.is_fallback { p.amber } else { p.accent };
            (info.label, tone, false, true, false)
        } else if state.starting_colab {
            let suffix = state
                .colab_boot_phase_elapsed_s
                .filter(|&s| s >= 1)
                .map(|s| format!("({s}s)"));
            let body = if let Some(ms) = boot_ms {
                if let Some(stage_txt) = ms
                    .bootstrap_stage
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let model_short =
                        resolve_colab_boot_model_short(Some(ms), None, configured_model.as_deref());
                    let phrase = format_granular_colab_stage(stage_txt, model_short.as_deref());
                    let accel = concise_colab_boot_accel(ms.accelerator, ms.high_mem);
                    if suffix.is_some() {
                        format!("Colab · {phrase} · {accel}")
                    } else {
                        format!("Colab · {phrase} · {accel}…")
                    }
                } else if suffix.is_some() {
                    "Colab · Starting".to_owned()
                } else {
                    "Colab · Starting…".to_owned()
                }
            } else if suffix.is_some() {
                "Colab · Starting".to_owned()
            } else {
                "Colab · Starting…".to_owned()
            };
            let label = clip_colab_progress_pill_label(&body, suffix.as_deref(), boot_max_chars);
            (label, p.accent, false, true, false)
        } else if state.stopping_colab {
            ("Colab · Stopping…".to_owned(), p.amber, false, true, false)
        } else if let Some(ms) = state.live_colab {
            if let Some(stage_txt) = ms
                .bootstrap_stage
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let model_short =
                    resolve_colab_boot_model_short(Some(ms), None, configured_model.as_deref());
                let phrase = format_granular_colab_stage(stage_txt, model_short.as_deref());
                let accel = concise_colab_boot_accel(ms.accelerator, ms.high_mem);
                let elapsed_s = (ms.started_unix > 0).then(|| {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    now.saturating_sub(ms.started_unix)
                });
                let suffix = elapsed_s.filter(|&s| s >= 1).map(|s| format!("({s}s)"));
                let body = if suffix.is_some() {
                    format!("Colab · {phrase} · {accel}")
                } else {
                    format!("Colab · {phrase} · {accel}…")
                };
                let label = clip_colab_progress_pill_label(&body, suffix.as_deref(), boot_max_chars);
                (label, p.accent, false, true, false)
            } else {
                let accel = ms.accelerator.short_label(ms.high_mem);
                let badge = design::short_model_badge(&ms.model_id);
                let (label, has_m) = if wide && !badge.is_empty() {
                    (format!("{accel} · {badge}"), true)
                } else {
                    (format!("Colab · {accel}"), false)
                };
                (label, p.green, false, false, has_m)
            }
        } else {
            ("Colab · Stopped".to_owned(), p.amber, true, false, false)
        }
    } else if let Some(ls) = state.live_local {
        let badge = design::short_model_badge(&ls.model_id);
        let (label, has_m) = if wide && !badge.is_empty() {
            (format!("Local · {badge}"), true)
        } else {
            ("Local · Live".to_owned(), false)
        };
        (label, p.green, false, false, has_m)
    } else if model.personas.iter().any(|pr| pr.state.is_live()) {
        let (label, has_m) = if wide {
            if let Some(cfg) = configured_model.as_deref() {
                let head = cfg.split(" (+").next().unwrap_or(cfg).trim();
                let badge = design::short_model_badge(head);
                if !badge.is_empty() {
                    (format!("Local · {badge}"), true)
                } else {
                    ("Local · Live".to_owned(), false)
                }
            } else {
                ("Local · Live".to_owned(), false)
            }
        } else {
            ("Local · Live".to_owned(), false)
        };
        (label, p.green, false, false, has_m)
    } else {
        ("Local · Stopped".to_owned(), p.amber, true, false, false)
    };

    let galley = egui::WidgetText::from(
        design::semibold(display_label.as_str(), 11.5_f32).color(Color32::PLACEHOLDER),
    )
    .into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    let gsz = galley.size();
    let dot_zone = 12.0_f32;
    let pill_w = (dot_zone + gsz.x + 16.0_f32).ceil();
    let pill_h = 26.0_f32;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(pill_w, pill_h), egui::Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, true, display_label.clone())
    });
    let hovered = resp.hovered() || resp.has_focus();
    let mix = if dot_hollow {
        if hovered {
            if dark { 0.18_f32 } else { 0.12_f32 }
        } else if dark {
            0.11_f32
        } else {
            0.07_f32
        }
    } else if hovered {
        if dark { 0.21_f32 } else { 0.14_f32 }
    } else if dark {
        0.14_f32
    } else {
        0.09_f32
    };
    let fill = p.panel.lerp_to_gamma(tone, mix);
    let ink = p.ink_on(tone, fill);
    let border = if resp.has_focus() {
        p.accent
    } else {
        ink.gamma_multiply(if hovered {
            0.65_f32
        } else if dot_hollow {
            0.36_f32
        } else {
            0.44_f32
        })
    };

    let painter = ui.painter();
    painter.rect(
        rect,
        egui::CornerRadius::same(13),
        fill,
        Stroke::new(
            if resp.has_focus() {
                1.15_f32
            } else if hovered {
                1.0_f32
            } else {
                0.85_f32
            },
            border,
        ),
        egui::StrokeKind::Inside,
    );
    if rect.width() > 26.0_f32 {
        painter.line_segment(
            [
                egui::pos2(rect.left() + 11.0_f32, rect.top() + 1.0_f32),
                egui::pos2(rect.right() - 11.0_f32, rect.top() + 1.0_f32),
            ],
            Stroke::new(0.85_f32, p.specular),
        );
    }
    let cy = rect.center().y;
    let dot_c = egui::pos2(rect.left() + 10.0_f32, cy);
    if dot_hollow {
        painter.circle_filled(dot_c, 2.8_f32, ink.gamma_multiply(0.16_f32));
        painter.circle_stroke(dot_c, 2.8_f32, Stroke::new(1.3_f32, ink));
    } else if dot_pulsing {
        let phase = 0.45_f32
            + 0.55_f32
                * (((ui.input(|i| i.time) * 3.2_f64).sin() as f32) * 0.5_f32 + 0.5_f32);
        painter.circle_filled(dot_c, 4.8_f32, ink.gamma_multiply(0.30_f32 * phase));
        painter.circle_filled(dot_c, 2.5_f32, ink);
    } else {
        painter.circle_filled(dot_c, 4.6_f32, ink.gamma_multiply(0.26_f32));
        painter.circle_filled(dot_c, 2.5_f32, ink);
    }
    painter.galley(
        egui::pos2(rect.left() + 7.5_f32 + dot_zone, cy - gsz.y * 0.5_f32),
        galley,
        ink,
    );

    let mut resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if resp.hovered() {
        let tip = if is_colab {
            if let Some((accel_kind, high_mem, progress)) = in_flight_boot {
                build_colab_boot_tooltip(
                    *accel_kind,
                    *high_mem,
                    progress.as_ref(),
                    boot_ms,
                    state.colab_boot_phase_elapsed_s,
                    configured_model.as_deref(),
                )
            } else if state.starting_colab {
                build_colab_starting_tooltip(
                    boot_ms,
                    state.colab_boot_phase_elapsed_s,
                    configured_model.as_deref(),
                )
            } else if state.stopping_colab {
                "Google Colab · Stopping…\nReleasing remote Colab VM and shutting down loopback bridge.\nClick to inspect status in Connection Settings".to_owned()
            } else if let Some(ms) = state.live_colab {
                if ms
                    .bootstrap_stage
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty())
                {
                    let elapsed_s = (ms.started_unix > 0).then(|| {
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        now.saturating_sub(ms.started_unix)
                    });
                    build_colab_boot_tooltip(
                        ms.accelerator,
                        ms.high_mem,
                        None,
                        Some(ms),
                        elapsed_s,
                        configured_model.as_deref(),
                    )
                } else {
                    build_colab_live_tooltip(ms, state.colab_live)
                }
            } else {
                let mut tip =
                    String::from("Google Colab · Stopped (no active VM running)");
                if let Some(cfg_model) = configured_model {
                    tip.push_str(&format!("\nConfigured model: {cfg_model}"));
                }
                tip.push_str("\nClick to open Connection Settings & start Colab");
                tip
            }
        } else if let Some(ls) = state.live_local {
            build_local_live_tooltip(ls)
        } else if model.personas.iter().any(|pr| pr.state.is_live()) {
            let mut tip =
                String::from("Local LLM · Live (external local /v1 endpoint serving active turns)");
            if let Some(cfg_model) = configured_route_model(model, route) {
                tip.push_str(&format!("\nConfigured model: {cfg_model}"));
            }
            tip.push_str("\nClick to open Connection Settings");
            tip
        } else {
            let mut tip =
                String::from("Local LLM · Stopped (no active local server running)");
            if let Some(cfg_model) = configured_route_model(model, route) {
                tip.push_str(&format!("\nConfigured model: {cfg_model}"));
            }
            tip.push_str("\nClick to open Connection Settings & start Local LLM");
            tip
        };
        resp = resp.on_hover_text(tip);
    }
    (resp.clicked(), showed_model)
}

struct TransportSeg<'a> {
    id_salt: &'static str,
    label: &'a str,
    tone: Color32,
    enabled: bool,
    optional: bool,
    tooltip: String,
    action: Action,
}

#[allow(clippy::too_many_arguments)]
fn paint_smart_transport(
    ui: &mut Ui,
    model: &StageModel,
    scope_work: Option<&str>,
    busy: bool,
    running: bool,
    has_open_work: bool,
    can_start_run: bool,
    viewport_w: f32,
    p: theme::Palette,
    dark: bool,
    actions: &mut Actions,
) {
    if ui.available_width() < 54.0_f32 {
        return;
    }
    let pulse = model.pulse_for_scope(scope_work);
    let global_paused = model
        .needs
        .iter()
        .any(|n| n.kind == model::NeedKind::Paused && n.reference == "global");
    let global_canceled = model.needs.iter().any(|n| {
        n.kind == model::NeedKind::Paused
            && n.reference == "global"
            && n.title.ends_with("canceled")
    });

    // When personas are actively live in the current scope (and global scheduling is not
    // paused), ALWAYS show calm amber `Pause · Drain · Cancel` — NEVER a coral-red `Resume`!
    // Show positive emerald `Resume` ONLY when something in scope is actually paused.
    let mut segs: Vec<TransportSeg<'_>> = Vec::with_capacity(3);
    if pulse.live > 0 && !global_paused {
        let label = if pulse.finishing { "Finishing…" } else { "Pause" };
        segs.push(TransportSeg {
            id_salt: "pause",
            label,
            tone: if pulse.finishing { p.muted } else { p.amber },
            enabled: !busy && !pulse.finishing,
            optional: false,
            tooltip: "Pause scheduling. Calls already in flight settle.".to_owned(),
            action: Action::Pause,
        });
        if !pulse.finishing {
            segs.push(TransportSeg {
                id_salt: "drain",
                label: "Drain",
                tone: p.amber,
                enabled: !busy,
                optional: true,
                tooltip: "Pause new call admission while in-flight work settles.".to_owned(),
                action: Action::Drain,
            });
        }
        segs.push(TransportSeg {
            id_salt: "cancel",
            label: "Cancel",
            tone: p.coral,
            enabled: !busy,
            optional: true,
            tooltip: "Cancel global scheduling and abort in-flight work.".to_owned(),
            action: Action::CancelGlobal,
        });
    } else if pulse.paused > 0 || global_paused {
        let scope = if global_paused {
            "global".to_owned()
        } else {
            scope_work
                .and_then(|wid| {
                    let wscope = format!("work:{wid}");
                    model
                        .needs
                        .iter()
                        .find(|n| n.kind == model::NeedKind::Paused && n.reference == wscope)
                        .map(|n| n.reference.clone())
                })
                .or_else(|| {
                    model
                        .needs
                        .iter()
                        .find(|n| {
                            n.kind == model::NeedKind::Paused
                                && scope_work.is_none_or(|wid| n.work.as_deref() == Some(wid))
                        })
                        .map(|n| n.reference.clone())
                })
                .or_else(|| {
                    model
                        .needs
                        .iter()
                        .find(|n| n.kind == model::NeedKind::Paused)
                        .map(|n| n.reference.clone())
                })
                .unwrap_or_else(|| "global".to_owned())
        };
        segs.push(TransportSeg {
            id_salt: "resume",
            label: "Resume",
            tone: p.green,
            enabled: !busy,
            optional: false,
            tooltip: format!("Re-enable scheduling for {scope}"),
            action: Action::Enable(scope),
        });
        if !global_canceled && (pulse.runner || running || pulse.live > 0) {
            segs.push(TransportSeg {
                id_salt: "cancel",
                label: "Cancel",
                tone: p.coral,
                enabled: !busy,
                optional: true,
                tooltip: "Cancel global scheduling and abort in-flight work.".to_owned(),
                action: Action::CancelGlobal,
            });
        }
    } else if (pulse.runner || running) && pulse.ready > 0 {
        let label = if pulse.finishing { "Finishing…" } else { "Pause" };
        segs.push(TransportSeg {
            id_salt: "pause",
            label,
            tone: if pulse.finishing { p.muted } else { p.amber },
            enabled: !busy && !pulse.finishing,
            optional: false,
            tooltip: "Pause scheduling. Calls already in flight settle.".to_owned(),
            action: Action::Pause,
        });
        if !pulse.finishing {
            segs.push(TransportSeg {
                id_salt: "drain",
                label: "Drain",
                tone: p.amber,
                enabled: !busy,
                optional: true,
                tooltip: "Pause new call admission while in-flight work settles.".to_owned(),
                action: Action::Drain,
            });
        }
        segs.push(TransportSeg {
            id_salt: "cancel",
            label: "Cancel",
            tone: p.coral,
            enabled: !busy,
            optional: true,
            tooltip: "Cancel global scheduling and abort in-flight work.".to_owned(),
            action: Action::CancelGlobal,
        });
    } else if pulse.ready > 0 && has_open_work && can_start_run {
        segs.push(TransportSeg {
            id_salt: "run",
            label: "Run",
            tone: p.teal,
            enabled: true,
            optional: false,
            tooltip: "Start following the workspace".to_owned(),
            action: Action::Run,
        });
    } else if pulse.waiting > 0 || pulse.stopped > 0 {
        let wake_lbl = if viewport_w < 1180.0_f32 || ui.available_width() < 120.0_f32 {
            "Wake"
        } else {
            "Wake / Resume"
        };
        segs.push(TransportSeg {
            id_salt: "wake",
            label: wake_lbl,
            tone: p.teal,
            enabled: !busy,
            optional: false,
            tooltip: "Review waiting or stopped personas and request fresh decisions".to_owned(),
            action: Action::ResumeAll,
        });
    } else if has_open_work && can_start_run {
        segs.push(TransportSeg {
            id_salt: "run",
            label: "Run",
            tone: p.teal,
            enabled: true,
            optional: false,
            tooltip: "Start following the workspace".to_owned(),
            action: Action::Run,
        });
    }

    if !segs.is_empty() {
        paint_transport_capsule(ui, segs, p, dark, actions);
    }
}

/// Cohesive 26px smoked-glass transport capsule grouping Pause · Drain · Cancel
/// (or Resume · Cancel / Run / Wake) under one rimmed surface with hairline dividers.
fn paint_transport_capsule(
    ui: &mut Ui,
    mut segs: Vec<TransportSeg<'_>>,
    p: theme::Palette,
    dark: bool,
    actions: &mut Actions,
) {
    const CAPSULE_H: f32 = 26.0_f32;
    const RADIUS: u8 = 13;
    let avail_w = ui.available_width();

    let measure = |ui: &Ui, list: &[TransportSeg<'_>]| -> (Vec<(Arc<egui::Galley>, f32)>, f32) {
        let n = list.len();
        let mut out = Vec::with_capacity(n);
        let mut sum = 0.0_f32;
        for (idx, seg) in list.iter().enumerate() {
            let neutral = !seg.enabled || seg.tone == p.muted;
            let rt = if neutral {
                design::medium(seg.label, 11.5_f32).color(Color32::PLACEHOLDER)
            } else {
                design::semibold(seg.label, 11.5_f32).color(Color32::PLACEHOLDER)
            };
            let g = egui::WidgetText::from(rt).into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::FontSelection::Default,
            );
            let pad_l = if idx == 0 { 11.0_f32 } else { 9.0_f32 };
            let pad_r = if idx + 1 == n { 11.0_f32 } else { 9.0_f32 };
            let seg_w = (pad_l + g.size().x + pad_r).ceil();
            sum += seg_w;
            out.push((g, seg_w));
        }
        (out, sum)
    };

    let (mut measured, mut total_w) = measure(ui, &segs);
    while total_w > avail_w && segs.len() > 1 {
        if let Some(drain_pos) = segs.iter().position(|s| s.id_salt == "drain" && s.optional) {
            segs.remove(drain_pos);
        } else if let Some(opt_pos) = segs.iter().rposition(|s| s.optional) {
            segs.remove(opt_pos);
        } else {
            break;
        }
        let pair = measure(ui, &segs);
        measured = pair.0;
        total_w = pair.1;
    }
    if total_w > avail_w + 1.0_f32 || segs.is_empty() {
        return;
    }

    let (rect, _) = ui.allocate_exact_size(egui::vec2(total_w, CAPSULE_H), egui::Sense::hover());
    let n = segs.len();

    let mut seg_rects = Vec::with_capacity(n);
    let mut x = rect.left();
    for (idx, (_, w)) in measured.iter().enumerate() {
        let x1 = if idx + 1 == n {
            rect.right()
        } else {
            (x + *w).min(rect.right())
        };
        seg_rects.push(egui::Rect::from_min_max(
            egui::pos2(x, rect.top()),
            egui::pos2(x1, rect.bottom()),
        ));
        x = x1;
    }

    let mut responses = Vec::with_capacity(n);
    let mut any_focused = false;
    let mut any_hovered = false;
    for (idx, seg) in segs.iter().enumerate() {
        let sense = if seg.enabled {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        };
        let mut resp = ui.interact(
            seg_rects[idx],
            ui.id().with(("stage-transport-capsule", seg.id_salt)),
            sense,
        );
        resp.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, seg.enabled, seg.label)
        });
        if seg.enabled {
            resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        }
        if resp.has_focus() {
            any_focused = true;
        }
        if seg.enabled && (resp.hovered() || resp.has_focus()) {
            any_hovered = true;
        }
        responses.push(resp);
    }

    let single_tone = (n == 1 && segs[0].enabled && segs[0].tone != p.muted).then_some(segs[0].tone);
    let capsule_fill = match single_tone {
        Some(tone) => {
            let base = if dark {
                p.plinth.lerp_to_gamma(p.panel, 0.45_f32)
            } else {
                p.field
            };
            base.lerp_to_gamma(tone, if dark { 0.14_f32 } else { 0.09_f32 })
        }
        None => {
            if dark {
                p.plinth.lerp_to_gamma(p.panel, 0.56_f32)
            } else {
                p.field.lerp_to_gamma(p.panel, 0.52_f32)
            }
        }
    };
    let capsule_border = if any_focused {
        p.accent
    } else if let Some(tone) = single_tone {
        p.border_for(tone)
    } else if any_hovered {
        p.border.lerp_to_gamma(p.muted, 0.35_f32)
    } else {
        p.border
    };

    let painter = ui.painter().with_clip_rect(rect.expand(1.0_f32));
    painter.rect_filled(rect, egui::CornerRadius::same(RADIUS), capsule_fill);

    let mut clicked_action: Option<Action> = None;
    for (idx, ((seg, (galley, _)), mut resp)) in segs
        .into_iter()
        .zip(measured)
        .zip(responses)
        .enumerate()
    {
        let sr = seg_rects[idx];
        let hovered = seg.enabled && (resp.hovered() || resp.has_focus());
        let seg_corners = egui::CornerRadius {
            nw: if idx == 0 { RADIUS } else { 0 },
            sw: if idx == 0 { RADIUS } else { 0 },
            ne: if idx + 1 == n { RADIUS } else { 0 },
            se: if idx + 1 == n { RADIUS } else { 0 },
        };
        let seg_fill = if hovered {
            let tint_mix = if dark { 0.24_f32 } else { 0.15_f32 };
            capsule_fill.lerp_to_gamma(seg.tone, tint_mix)
        } else {
            capsule_fill
        };
        if hovered {
            painter.rect_filled(sr.shrink(0.75_f32), seg_corners, seg_fill);
        }
        if idx > 0 {
            painter.line_segment(
                [
                    egui::pos2(sr.left(), rect.top() + 5.5_f32),
                    egui::pos2(sr.left(), rect.bottom() - 5.5_f32),
                ],
                Stroke::new(0.85_f32, p.hairline),
            );
        }
        let ink = if !seg.enabled {
            p.muted_subtle()
        } else if seg.tone == p.muted {
            if hovered { p.text } else { p.muted }
        } else {
            p.ink_on(seg.tone, seg_fill)
        };
        let gsz = galley.size();
        let pad_l = if idx == 0 { 11.0_f32 } else { 9.0_f32 };
        let pad_r = if idx + 1 == n { 11.0_f32 } else { 9.0_f32 };
        let text_cx = sr.left() + pad_l + (sr.width() - pad_l - pad_r) * 0.5_f32;
        painter.galley(
            egui::pos2(text_cx - gsz.x * 0.5_f32, sr.center().y - gsz.y * 0.5_f32),
            galley,
            ink,
        );
        if resp.hovered() {
            resp = resp.on_hover_text(seg.tooltip);
        }
        if seg.enabled && resp.clicked() {
            clicked_action = Some(seg.action);
        }
    }

    painter.rect_stroke(
        rect,
        egui::CornerRadius::same(RADIUS),
        Stroke::new(
            if any_focused { 1.15_f32 } else { 0.85_f32 },
            capsule_border,
        ),
        egui::StrokeKind::Inside,
    );
    if rect.width() > 26.0_f32 {
        painter.line_segment(
            [
                egui::pos2(rect.left() + 11.0_f32, rect.top() + 1.0_f32),
                egui::pos2(rect.right() - 11.0_f32, rect.top() + 1.0_f32),
            ],
            Stroke::new(0.85_f32, p.specular),
        );
    }

    if let Some(act) = clicked_action {
        actions.push(act);
    }
}

/// Tactile Command Palette trigger with full untruncated `"Search or jump…"` hint
/// and an inset `Ctrl+K` / `⌘K` keycap box (WCAG AA contrast even while loading).
fn paint_command_trigger(
    ui: &mut Ui,
    shortcut: &str,
    viewport_w: f32,
    avail_w: f32,
    ready: bool,
    disabled_tip: &str,
    p: theme::Palette,
) -> bool {
    let key_pad = egui::vec2(5.0_f32, 2.0_f32);
    let key_measure = egui::WidgetText::from(
        design::mono_bold(shortcut, 10.0_f32).color(Color32::PLACEHOLDER),
    )
    .into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    let key_box_w = key_measure.size().x + key_pad.x * 2.0_f32;
    let full_hint_w = egui::WidgetText::from(RichText::new("Search or jump…").size(12.0_f32))
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        )
        .size()
        .x;
    let med_hint_w = egui::WidgetText::from(RichText::new("Jump…").size(12.0_f32))
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        )
        .size()
        .x;
    let full_pill_w = (22.0_f32 + full_hint_w + 6.0_f32 + key_box_w + 6.0_f32)
        .ceil()
        .max(166.0_f32);
    let med_pill_w = (22.0_f32 + med_hint_w + 6.0_f32 + key_box_w + 6.0_f32)
        .ceil()
        .max(118.0_f32);

    let tier_full = viewport_w >= 1260.0_f32 && avail_w >= full_pill_w + 4.0_f32;
    let tier_med = !tier_full && viewport_w >= 1000.0_f32 && avail_w >= med_pill_w + 4.0_f32;
    let compact_label = if cfg!(target_os = "macos") {
        "⌘K"
    } else {
        "Ctrl+K"
    };
    let compact_galley = (!tier_full && !tier_med).then(|| {
        egui::WidgetText::from(
            design::mono_bold(compact_label, 10.5_f32).color(Color32::PLACEHOLDER),
        )
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        )
    });
    let pill_w = if tier_full {
        full_pill_w
    } else if tier_med {
        med_pill_w
    } else {
        compact_galley
            .as_ref()
            .map_or(56.0_f32, |g| (g.size().x + 28.0_f32).ceil().max(56.0_f32))
    };
    let pill_h = 26.0_f32;
    let sense = if ready {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, mut resp) = ui.allocate_exact_size(egui::vec2(pill_w, pill_h), sense);
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ready, "Jump or command")
    });
    let hovered = ready && (resp.hovered() || resp.has_focus());
    let fill = if hovered { p.hover } else { p.field };
    let stroke = if ready && resp.has_focus() {
        Stroke::new(1.2_f32, p.accent)
    } else if hovered {
        Stroke::new(0.95_f32, p.border.lerp_to_gamma(p.accent, 0.45_f32))
    } else {
        Stroke::new(0.85_f32, p.border)
    };
    // Calibrated WCAG AA (>= 4.55:1) ink across both Graphite Dark and Paper Light,
    // including disabled/loading states.
    let fg = if !ready {
        p.muted_subtle()
    } else if hovered {
        p.text
    } else {
        p.muted
    };
    let key_fg = if !ready {
        p.muted_subtle()
    } else if hovered {
        p.text
    } else {
        p.muted
    };
    let painter = ui.painter();
    painter.rect(
        rect,
        egui::CornerRadius::same(7),
        fill,
        stroke,
        egui::StrokeKind::Inside,
    );

    if let Some(compact_g) = compact_galley {
        let icon_sz = 11.0_f32;
        let sz = compact_g.size();
        let total_w = icon_sz + 5.0_f32 + sz.x;
        let start_x = rect.center().x - total_w * 0.5_f32;
        let icon_rect = egui::Rect::from_center_size(
            egui::pos2(start_x + icon_sz * 0.5_f32, rect.center().y),
            egui::Vec2::splat(icon_sz),
        );
        theme::paint_icon(painter, icon_rect, Icon::Search, fg);
        painter.galley(
            egui::pos2(start_x + icon_sz + 5.0_f32, rect.center().y - sz.y * 0.5_f32),
            compact_g,
            key_fg,
        );
    } else {
        let icon_rect = egui::Rect::from_center_size(
            egui::pos2(rect.left() + 12.0_f32, rect.center().y),
            egui::Vec2::splat(12.0_f32),
        );
        theme::paint_icon(painter, icon_rect, Icon::Search, fg);

        let key_sz = key_measure.size();
        let key_rect = egui::Rect::from_min_size(
            egui::pos2(
                rect.right() - 5.0_f32 - key_box_w,
                rect.center().y - (key_sz.y + key_pad.y * 2.0_f32) * 0.5_f32,
            ),
            egui::vec2(key_box_w, key_sz.y + key_pad.y * 2.0_f32),
        );
        painter.rect(
            key_rect,
            egui::CornerRadius::same(4),
            p.panel,
            Stroke::new(0.75_f32, p.border),
            egui::StrokeKind::Inside,
        );
        painter.galley(
            egui::pos2(
                key_rect.center().x - key_sz.x * 0.5_f32,
                key_rect.center().y - key_sz.y * 0.5_f32,
            ),
            key_measure,
            key_fg,
        );

        let label_x = icon_rect.right() + 6.0_f32;
        let max_label_w = (key_rect.left() - label_x - 5.0_f32).max(16.0_f32);
        let hint = if tier_full {
            "Search or jump…"
        } else {
            "Jump…"
        };
        let label_galley = egui::WidgetText::from(
            RichText::new(hint).size(12.0_f32).color(fg),
        )
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Truncate),
            max_label_w,
            egui::FontSelection::Default,
        );
        let lsz = label_galley.size();
        painter.galley(
            egui::pos2(label_x, rect.center().y - lsz.y * 0.5_f32),
            label_galley,
            fg,
        );
    }

    if ready {
        resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        if resp.hovered() {
            resp = resp.on_hover_text(format!(
                "Jump to a persona, work, outcome, delivery, or command ({shortcut})"
            ));
        }
        resp.clicked()
    } else {
        resp.on_hover_text(disabled_tip);
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StudioNavMode {
    Expanded,
    CompactMenu,
    IconMenu,
}

fn persona_in_work_scope(model: &StageModel, persona_id: &str, work_id: &str) -> bool {
    model
        .persona(persona_id)
        .is_some_and(|person| person.works.iter().any(|w| w == work_id))
        || model
            .work(work_id)
            .is_some_and(|work| work.members.iter().any(|m| m == persona_id))
        || model.persona_in_work(persona_id, work_id).is_some()
}

/// Borderless focal Studio navigation: clean typographic room triggers on wide viewports,
/// collapsing gracefully into a single calm `Studio` menu (and compact icon+chevron button
/// at ultra-tight widths) without ever disappearing.
fn paint_focal_studio_nav(
    ui: &mut Ui,
    model: &StageModel,
    active_tool: Option<Tool>,
    find_shortcut: &str,
    mode: StudioNavMode,
    p: theme::Palette,
    actions: &mut Actions,
) {
    let needs_count = model.needs.len();
    let needs_badge = (needs_count > 0).then(|| needs_count.to_string());
    let work_active = matches!(
        active_tool,
        Some(Tool::Activity | Tool::Responsibilities | Tool::Agreements)
    );
    let chars_active = matches!(
        active_tool,
        Some(Tool::Profile | Tool::Character | Tool::Atlas)
    );
    let files_active = active_tool == Some(Tool::Artifacts);
    let secondary_active = matches!(active_tool, Some(Tool::Delivery | Tool::Inbox));

    if mode == StudioNavMode::Expanded {
        let measure_link_w = |label: &str, active: bool| -> f32 {
            let g = egui::WidgetText::from(if active {
                design::semibold(label, 12.5_f32).color(Color32::PLACEHOLDER)
            } else {
                design::medium(label, 12.5_f32).color(Color32::PLACEHOLDER)
            })
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::FontSelection::Default,
            );
            (g.size().x + 18.0_f32).ceil()
        };
        let expanded_w = measure_link_w("Work", work_active)
            + measure_link_w("Characters", chars_active)
            + measure_link_w("Files", files_active)
            + 24.0_f32
            + 12.0_f32;
        ui.allocate_ui_with_layout(
            egui::vec2(expanded_w, 26.0_f32),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.spacing_mut().item_spacing.x = 4.0_f32;
                if paint_studio_nav_link(
                    ui,
                    "Work",
                    work_active,
                    if work_active {
                        "Return to Stage (close Activity board)"
                    } else {
                        "Activity board, responsibilities & agreements"
                    },
                    p,
                ) {
                    if work_active {
                        actions.push(Action::CloseTool);
                    } else {
                        actions.push(Action::OpenTool(Tool::Activity));
                    }
                }
                if paint_studio_nav_link(
                    ui,
                    "Characters",
                    chars_active,
                    if chars_active {
                        "Return to Stage (close Characters)"
                    } else {
                        "Character Atlas, Character Lab & persona profiles"
                    },
                    p,
                ) {
                    if chars_active {
                        actions.push(Action::CloseTool);
                    } else {
                        actions.push(Action::OpenTool(Tool::Atlas));
                    }
                }
                if paint_studio_nav_link(
                    ui,
                    "Files",
                    files_active,
                    if files_active {
                        "Return to Stage (close Files)"
                    } else {
                        "Workspace files & artifacts"
                    },
                    p,
                ) {
                    if files_active {
                        actions.push(Action::CloseTool);
                    } else {
                        actions.push(Action::OpenTool(Tool::Artifacts));
                    }
                }

                // Calm borderless overflow trigger (`⋯`) for secondary spaces.
                let popup_id = egui::Id::new("stage-top-studio-more");
                let popup_open = egui::Popup::is_id_open(ui.ctx(), popup_id);
                let (rect, resp) =
                    ui.allocate_exact_size(egui::vec2(24.0_f32, 26.0_f32), egui::Sense::click());
                resp.widget_info(|| {
                    egui::WidgetInfo::labeled(
                        egui::WidgetType::Button,
                        true,
                        "More Studio tools",
                    )
                });
                let hovered = resp.hovered() || resp.has_focus() || popup_open;
                let painter = ui.painter();
                if hovered {
                    painter.rect_filled(rect, egui::CornerRadius::same(7), p.hover);
                }
                if resp.has_focus() {
                    painter.rect_stroke(
                        rect,
                        egui::CornerRadius::same(7),
                        Stroke::new(1.1_f32, p.accent),
                        egui::StrokeKind::Inside,
                    );
                }
                let dot_fg = if secondary_active {
                    p.ink_on(p.accent, if hovered { p.hover } else { p.panel })
                } else if hovered {
                    p.text
                } else {
                    p.muted
                };
                let c = rect.center();
                for dx in [-4.5_f32, 0.0_f32, 4.5_f32] {
                    painter.circle_filled(egui::pos2(c.x + dx, c.y), 1.35_f32, dot_fg);
                }
                if needs_count > 0 {
                    painter.circle_filled(
                        egui::pos2(rect.right() - 5.0_f32, rect.top() + 5.5_f32),
                        2.2_f32,
                        p.ink_on(p.amber, p.panel),
                    );
                }
                let mut resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                if !popup_open {
                    resp = resp.on_hover_text("More Studio rooms & tools");
                }
                egui::Popup::menu(&resp)
                    .id(popup_id)
                    .align(egui::RectAlign::BOTTOM_END)
                    .gap(5.0_f32)
                    .frame(top_menu_frame(ui, p))
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .show(|ui| {
                        ui.set_width(228.0_f32);
                        ui.spacing_mut().item_spacing.y = 2.0_f32;
                        if paint_top_menu_item(
                            ui,
                            "Delivery desk",
                            None,
                            None,
                            active_tool == Some(Tool::Delivery),
                            None,
                            p,
                        ) {
                            if active_tool == Some(Tool::Delivery) {
                                actions.push(Action::CloseTool);
                            } else {
                                actions.push(Action::OpenTool(Tool::Delivery));
                            }
                            ui.close();
                        }
                        if paint_top_menu_item(
                            ui,
                            "Needs you",
                            None,
                            needs_badge.as_deref(),
                            active_tool == Some(Tool::Inbox),
                            Some(p.amber),
                            p,
                        ) {
                            if active_tool == Some(Tool::Inbox) {
                                actions.push(Action::CloseTool);
                            } else {
                                actions.push(Action::OpenTool(Tool::Inbox));
                            }
                            ui.close();
                        }
                        if paint_top_menu_item(ui, "Relationships", None, None, false, None, p) {
                            actions.push(Action::OpenRelationships);
                            ui.close();
                        }
                        if paint_top_menu_item(ui, "Command bench", None, None, false, None, p) {
                            actions.push(Action::CommandBench);
                            ui.close();
                        }
                        ui.add_space(2.0_f32);
                        design::divider_h(ui);
                        ui.add_space(2.0_f32);
                        if paint_top_menu_item(
                            ui,
                            "Find in workspace…",
                            None,
                            Some(find_shortcut),
                            false,
                            None,
                            p,
                        ) {
                            actions.push(Action::Find);
                            ui.close();
                        }
                        if paint_top_menu_item(ui, "Operator desk…", None, None, false, None, p) {
                            actions.push(Action::OperatorDesk);
                            ui.close();
                        }
                    });
            },
        );
    } else {
        // Compact single borderless `Studio ▾` menu trigger (or compact ~38px icon+chevron
        // trigger at ultra-tight widths) so Studio navigation is always reachable.
        let popup_id = egui::Id::new("stage-top-studio-compact");
        let popup_open = egui::Popup::is_id_open(ui.ctx(), popup_id);
        let any_space_active = work_active || chars_active || files_active || secondary_active;
        let icon_only = mode == StudioNavMode::IconMenu;
        let chev_sz = 8.5_f32;
        let label_galley = (!icon_only).then(|| {
            egui::WidgetText::from(if any_space_active {
                design::semibold("Studio", 12.0_f32).color(Color32::PLACEHOLDER)
            } else {
                design::medium("Studio", 12.0_f32).color(Color32::PLACEHOLDER)
            })
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::FontSelection::Default,
            )
        });
        let pad_x = if icon_only { 7.0_f32 } else { 8.0_f32 };
        let btn_w = match &label_galley {
            Some(g) => (pad_x * 2.0_f32 + g.size().x + 4.0_f32 + chev_sz).ceil(),
            None => (pad_x * 2.0_f32 + 10.0_f32 + 4.0_f32 + chev_sz).ceil(),
        };
        let (rect, resp) =
            ui.allocate_exact_size(egui::vec2(btn_w, 26.0_f32), egui::Sense::click());
        resp.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "Studio navigation")
        });
        let hovered = resp.hovered() || resp.has_focus() || popup_open;
        let dark = p.dark;
        let active_fill = p
            .panel
            .lerp_to_gamma(p.accent, if dark { 0.14_f32 } else { 0.09_f32 });
        let bg = if any_space_active {
            if hovered {
                p.panel
                    .lerp_to_gamma(p.accent, if dark { 0.20_f32 } else { 0.14_f32 })
            } else {
                active_fill
            }
        } else if hovered {
            p.hover
        } else {
            Color32::TRANSPARENT
        };
        let painter = ui.painter();
        if bg != Color32::TRANSPARENT {
            painter.rect_filled(rect, egui::CornerRadius::same(7), bg);
        }
        if resp.has_focus() {
            painter.rect_stroke(
                rect,
                egui::CornerRadius::same(7),
                Stroke::new(1.1_f32, p.accent),
                egui::StrokeKind::Inside,
            );
        } else if any_space_active {
            painter.rect_stroke(
                rect,
                egui::CornerRadius::same(7),
                Stroke::new(0.8_f32, p.border_for(p.accent)),
                egui::StrokeKind::Inside,
            );
        }
        let surface_behind = if bg == Color32::TRANSPARENT { p.panel } else { bg };
        let fg = if any_space_active {
            p.ink_on(p.accent, surface_behind)
        } else if hovered {
            p.text
        } else {
            p.muted
        };
        let cy = rect.center().y;
        if let Some(galley) = label_galley {
            let gsz = galley.size();
            painter.galley(
                egui::pos2(rect.left() + pad_x, cy - gsz.y * 0.5_f32),
                galley,
                fg,
            );
        } else {
            let grid_left = rect.left() + pad_x;
            let grid_top = cy - 5.0_f32;
            for (dx, dy) in [
                (0.0_f32, 0.0_f32),
                (6.0_f32, 0.0_f32),
                (0.0_f32, 6.0_f32),
                (6.0_f32, 6.0_f32),
            ] {
                painter.rect_filled(
                    egui::Rect::from_min_size(
                        egui::pos2(grid_left + dx, grid_top + dy),
                        egui::Vec2::splat(4.0_f32),
                    ),
                    egui::CornerRadius::same(1),
                    fg,
                );
            }
        }
        let chev_rect = egui::Rect::from_center_size(
            egui::pos2(rect.right() - pad_x - chev_sz * 0.5_f32, cy + 0.5_f32),
            egui::Vec2::splat(chev_sz),
        );
        theme::paint_icon(painter, chev_rect, Icon::ChevronDown, fg);
        if needs_count > 0 {
            painter.circle_filled(
                egui::pos2(rect.right() - 4.0_f32, rect.top() + 5.0_f32),
                2.2_f32,
                p.ink_on(p.amber, p.panel),
            );
        }
        let mut resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        if !popup_open {
            resp = resp.on_hover_text("Open Studio rooms & tools");
        }
        egui::Popup::menu(&resp)
            .id(popup_id)
            .align(egui::RectAlign::BOTTOM_END)
            .gap(5.0_f32)
            .frame(top_menu_frame(ui, p))
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .show(|ui| {
                ui.set_width(232.0_f32);
                ui.spacing_mut().item_spacing.y = 2.0_f32;
                ui.add_space(2.0_f32);
                ui.horizontal(|ui| {
                    ui.add_space(8.0_f32);
                    ui.label(design::caption("Studio spaces", p.muted_subtle()));
                });
                if paint_top_menu_item(ui, "Work & activity", None, None, work_active, None, p) {
                    if work_active {
                        actions.push(Action::CloseTool);
                    } else {
                        actions.push(Action::OpenTool(Tool::Activity));
                    }
                    ui.close();
                }
                if paint_top_menu_item(
                    ui,
                    "Characters & atlas",
                    None,
                    None,
                    chars_active,
                    None,
                    p,
                ) {
                    if chars_active {
                        actions.push(Action::CloseTool);
                    } else {
                        actions.push(Action::OpenTool(Tool::Atlas));
                    }
                    ui.close();
                }
                if paint_top_menu_item(ui, "Files & artifacts", None, None, files_active, None, p) {
                    if files_active {
                        actions.push(Action::CloseTool);
                    } else {
                        actions.push(Action::OpenTool(Tool::Artifacts));
                    }
                    ui.close();
                }
                if paint_top_menu_item(
                    ui,
                    "Delivery desk",
                    None,
                    None,
                    active_tool == Some(Tool::Delivery),
                    None,
                    p,
                ) {
                    if active_tool == Some(Tool::Delivery) {
                        actions.push(Action::CloseTool);
                    } else {
                        actions.push(Action::OpenTool(Tool::Delivery));
                    }
                    ui.close();
                }
                if paint_top_menu_item(
                    ui,
                    "Needs you",
                    None,
                    needs_badge.as_deref(),
                    active_tool == Some(Tool::Inbox),
                    Some(p.amber),
                    p,
                ) {
                    if active_tool == Some(Tool::Inbox) {
                        actions.push(Action::CloseTool);
                    } else {
                        actions.push(Action::OpenTool(Tool::Inbox));
                    }
                    ui.close();
                }
                if paint_top_menu_item(ui, "Relationships", None, None, false, None, p) {
                    actions.push(Action::OpenRelationships);
                    ui.close();
                }
                ui.add_space(2.0_f32);
                design::divider_h(ui);
                ui.add_space(2.0_f32);
                if paint_top_menu_item(ui, "Command bench", None, None, false, None, p) {
                    actions.push(Action::CommandBench);
                    ui.close();
                }
                if paint_top_menu_item(
                    ui,
                    "Find in workspace…",
                    None,
                    Some(find_shortcut),
                    false,
                    None,
                    p,
                ) {
                    actions.push(Action::Find);
                    ui.close();
                }
                if paint_top_menu_item(ui, "Operator desk…", None, None, false, None, p) {
                    actions.push(Action::OperatorDesk);
                    ui.close();
                }
            });
    }
}

fn paint_studio_nav_link(
    ui: &mut Ui,
    label: &str,
    active: bool,
    tooltip: &str,
    p: theme::Palette,
) -> bool {
    let galley = egui::WidgetText::from(if active {
        design::semibold(label, 12.5_f32).color(Color32::PLACEHOLDER)
    } else {
        design::medium(label, 12.5_f32).color(Color32::PLACEHOLDER)
    })
    .into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    let gsz = galley.size();
    let dark = p.dark;
    let pad_x = 9.0_f32;
    let btn_w = (gsz.x + pad_x * 2.0_f32).ceil();
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(btn_w, 26.0_f32), egui::Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
    let hovered = resp.hovered() || resp.has_focus();
    let active_fill = p
        .panel
        .lerp_to_gamma(p.accent, if dark { 0.14_f32 } else { 0.09_f32 });
    let bg = if active {
        if hovered {
            p.panel
                .lerp_to_gamma(p.accent, if dark { 0.20_f32 } else { 0.14_f32 })
        } else {
            active_fill
        }
    } else if hovered {
        p.hover
    } else {
        Color32::TRANSPARENT
    };
    let surface_behind = if bg == Color32::TRANSPARENT { p.panel } else { bg };
    let fg = if active {
        p.ink_on(p.accent, surface_behind)
    } else if hovered {
        p.text
    } else {
        p.muted
    };
    let painter = ui.painter();
    if bg != Color32::TRANSPARENT {
        painter.rect_filled(rect, egui::CornerRadius::same(7), bg);
    }
    if resp.has_focus() {
        painter.rect_stroke(
            rect,
            egui::CornerRadius::same(7),
            Stroke::new(1.1_f32, p.accent),
            egui::StrokeKind::Inside,
        );
    } else if active {
        painter.rect_stroke(
            rect,
            egui::CornerRadius::same(7),
            Stroke::new(0.8_f32, p.border_for(p.accent)),
            egui::StrokeKind::Inside,
        );
    }
    painter.galley(
        egui::pos2(rect.left() + pad_x, rect.center().y - gsz.y * 0.5_f32),
        galley,
        fg,
    );
    if active {
        painter.line_segment(
            [
                egui::pos2(rect.left() + pad_x, rect.bottom() - 1.5_f32),
                egui::pos2(rect.right() - pad_x, rect.bottom() - 1.5_f32),
            ],
            Stroke::new(1.75_f32, fg),
        );
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip)
        .clicked()
}

/// Borderless-at-rest 26×26px top bar icon button (Settings, etc.) with lazy tooltip formatting.
fn paint_topbar_icon_button(
    ui: &mut Ui,
    icon: Icon,
    a11y_label: &str,
    tooltip_fn: impl FnOnce() -> String,
    p: theme::Palette,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(26.0_f32, 26.0_f32), egui::Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, a11y_label));
    let hovered = resp.hovered() || resp.has_focus();
    let painter = ui.painter();
    if hovered {
        painter.rect_filled(rect, egui::CornerRadius::same(7), p.hover);
    }
    if resp.has_focus() {
        painter.rect_stroke(
            rect,
            egui::CornerRadius::same(7),
            Stroke::new(1.1_f32, p.accent),
            egui::StrokeKind::Inside,
        );
    }
    let fg = if hovered { p.text } else { p.muted };
    theme::paint_icon(painter, rect.shrink(5.5_f32), icon, fg);
    let mut resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if resp.hovered() {
        resp = resp.on_hover_text(tooltip_fn());
    }
    resp.clicked()
}

/// Borderless-at-rest 26×26px Sun/Moon vector theme switcher button.
fn paint_theme_icon_button(ui: &mut Ui, dark: bool, p: theme::Palette) -> bool {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(26.0_f32, 26.0_f32), egui::Sense::click());
    let tip = if dark {
        "Switch to Paper Light"
    } else {
        "Switch to Graphite Dark"
    };
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, tip));
    let hovered = resp.hovered() || resp.has_focus();
    let surface_behind = if hovered { p.hover } else { p.panel };
    let fg = if hovered {
        if dark { p.amber } else { p.text }
    } else {
        p.muted
    };
    let painter = ui.painter();
    if hovered {
        painter.rect_filled(rect, egui::CornerRadius::same(7), p.hover);
    }
    if resp.has_focus() {
        painter.rect_stroke(
            rect,
            egui::CornerRadius::same(7),
            Stroke::new(1.1_f32, p.accent),
            egui::StrokeKind::Inside,
        );
    }
    let c = rect.center();
    if dark {
        // Crisp vector Sun inviting Paper Light
        painter.circle_stroke(c, 3.1_f32, Stroke::new(1.25_f32, fg));
        for i in 0..8 {
            let a = (i as f32) * std::f32::consts::FRAC_PI_4;
            let p0 = c + egui::vec2(a.cos() * 4.9_f32, a.sin() * 4.9_f32);
            let p1 = c + egui::vec2(a.cos() * 6.8_f32, a.sin() * 6.8_f32);
            painter.line_segment([p0, p1], Stroke::new(1.15_f32, fg));
        }
    } else {
        // Crisp vector crescent Moon inviting Graphite Dark
        let moon_c = c + egui::vec2(-0.5_f32, 0.2_f32);
        painter.circle_filled(moon_c, 5.4_f32, fg);
        painter.circle_filled(
            moon_c + egui::vec2(2.6_f32, -2.0_f32),
            4.6_f32,
            surface_behind,
        );
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tip)
        .clicked()
}

/// Primary split CTA: crisp `13.5pt` SemiBold `+ Brief` (one-click new brief) seamlessly
/// joined with a compact `▾` menu chevron (Persona, Evening Tea, Invite, optional Amend Brief).
#[allow(clippy::too_many_arguments)]
fn paint_new_menu_button(
    ui: &mut Ui,
    ready: bool,
    has_open_work: bool,
    invite_work: Option<&str>,
    viewport_w: f32,
    disabled_tip: &str,
    p: theme::Palette,
    dark: bool,
    actions: &mut Actions,
) {
    let popup_id = egui::Id::new("stage-top-new-menu");
    let popup_open = ready && egui::Popup::is_id_open(ui.ctx(), popup_id);
    let compact = viewport_w < 860.0_f32;
    let label_galley = (!compact).then(|| {
        egui::WidgetText::from(design::semibold("Brief", 13.5_f32).color(Color32::PLACEHOLDER))
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::FontSelection::Default,
            )
    });
    let chev_w = 20.0_f32;
    let main_w = label_galley
        .as_ref()
        .map_or(28.0_f32, |g| (9.0_f32 + 10.5_f32 + 4.5_f32 + g.size().x + 8.0_f32).ceil());
    let btn_w = if label_galley.is_some() {
        main_w + chev_w
    } else {
        28.0_f32
    };
    let btn_h = 28.0_f32;
    let sense = if ready {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };

    let (base_fill, hover_fill, ink, rest_stroke) = if !ready {
        let bg = if dark { p.field } else { p.header };
        (bg, bg, p.muted_subtle(), Stroke::new(0.75_f32, p.hairline))
    } else if dark {
        (
            Color32::from_rgb(235, 155, 111),
            Color32::from_rgb(244, 170, 128),
            Color32::from_rgb(35, 29, 26),
            Stroke::NONE,
        )
    } else {
        (
            Color32::from_rgb(185, 83, 53),
            Color32::from_rgb(166, 71, 43),
            Color32::from_rgb(255, 253, 248),
            Stroke::NONE,
        )
    };

    let menu_trigger_resp = if let Some(g) = label_galley {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(btn_w, btn_h), egui::Sense::hover());
        let split_x = rect.right() - chev_w;
        let main_rect = egui::Rect::from_min_max(rect.min, egui::pos2(split_x, rect.bottom()));
        let chev_rect = egui::Rect::from_min_max(egui::pos2(split_x, rect.top()), rect.max);

        let mut main_resp =
            ui.interact(main_rect, ui.id().with("stage-top-new-brief"), sense);
        main_resp.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, ready, "New brief")
        });
        let mut chev_resp =
            ui.interact(chev_rect, ui.id().with("stage-top-new-chevron"), sense);
        chev_resp.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, ready, "More create actions")
        });

        let main_hov = ready && (main_resp.hovered() || main_resp.has_focus());
        let chev_hov = ready && (chev_resp.hovered() || chev_resp.has_focus() || popup_open);
        let any_focus = ready && (main_resp.has_focus() || chev_resp.has_focus());
        let stroke = if any_focus {
            Stroke::new(1.25_f32, p.text)
        } else {
            rest_stroke
        };

        let painter = ui.painter();
        painter.rect_filled(rect, egui::CornerRadius::same(7), base_fill);
        if main_hov {
            painter.rect_filled(
                main_rect,
                egui::CornerRadius {
                    nw: 7,
                    sw: 7,
                    ne: 0,
                    se: 0,
                },
                hover_fill,
            );
        }
        if chev_hov {
            painter.rect_filled(
                chev_rect,
                egui::CornerRadius {
                    nw: 0,
                    sw: 0,
                    ne: 7,
                    se: 7,
                },
                hover_fill,
            );
        }
        if stroke != Stroke::NONE {
            painter.rect_stroke(
                rect,
                egui::CornerRadius::same(7),
                stroke,
                egui::StrokeKind::Inside,
            );
        }
        // Subtle vertical split hairline between `+ Brief` and `▾`
        painter.line_segment(
            [
                egui::pos2(split_x, rect.top() + 5.0_f32),
                egui::pos2(split_x, rect.bottom() - 5.0_f32),
            ],
            Stroke::new(0.75_f32, ink.gamma_multiply(0.28_f32)),
        );

        let cy = rect.center().y;
        let plus_rect = egui::Rect::from_center_size(
            egui::pos2(main_rect.left() + 14.0_f32, cy),
            egui::Vec2::splat(10.5_f32),
        );
        theme::paint_icon(painter, plus_rect, Icon::Plus, ink);
        let gsz = g.size();
        painter.galley(
            egui::pos2(plus_rect.right() + 4.5_f32, cy - gsz.y * 0.5_f32),
            g,
            ink,
        );
        let chev_icon_rect = egui::Rect::from_center_size(
            egui::pos2(chev_rect.center().x, cy + 0.5_f32),
            egui::Vec2::splat(8.5_f32),
        );
        theme::paint_icon(painter, chev_icon_rect, Icon::ChevronDown, ink);

        if !ready {
            main_resp.on_hover_text(disabled_tip);
            chev_resp.on_hover_text(disabled_tip);
            return;
        }
        main_resp = main_resp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Give the personas new work");
        if main_resp.clicked() {
            actions.push(Action::NewBrief);
        }
        chev_resp = chev_resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        if !popup_open {
            chev_resp = chev_resp.on_hover_text("New brief, persona, Evening Tea, or invite");
        }
        chev_resp
    } else {
        let (rect, mut resp) = ui.allocate_exact_size(egui::vec2(btn_w, btn_h), sense);
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, ready, "New"));
        let hovered = ready && (resp.hovered() || resp.has_focus() || popup_open);
        let fill = if hovered { hover_fill } else { base_fill };
        let stroke = if ready && resp.has_focus() {
            Stroke::new(1.25_f32, p.text)
        } else {
            rest_stroke
        };
        let painter = ui.painter();
        painter.rect(
            rect,
            egui::CornerRadius::same(7),
            fill,
            stroke,
            egui::StrokeKind::Inside,
        );
        let plus_rect = egui::Rect::from_center_size(rect.center(), egui::Vec2::splat(11.5_f32));
        theme::paint_icon(painter, plus_rect, Icon::Plus, ink);

        if !ready {
            resp.on_hover_text(disabled_tip);
            return;
        }
        resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        if !popup_open {
            resp = resp.on_hover_text("Create a new brief, persona, Evening Tea, or invite");
        }
        resp
    };

    egui::Popup::menu(&menu_trigger_resp)
        .id(popup_id)
        .align(egui::RectAlign::BOTTOM_END)
        .gap(5.0_f32)
        .frame(top_menu_frame(ui, p))
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show(|ui| {
            ui.set_width(232.0_f32);
            ui.spacing_mut().item_spacing.y = 2.0_f32;
            if paint_top_menu_item(
                ui,
                "New brief",
                Some("Give the personas new work"),
                None,
                false,
                None,
                p,
            ) {
                actions.push(Action::NewBrief);
                ui.close();
            }
            if paint_top_menu_item(
                ui,
                "New persona",
                Some("Add a persona to the ensemble"),
                None,
                false,
                None,
                p,
            ) {
                actions.push(Action::NewPersona);
                ui.close();
            }
            if paint_top_menu_item(
                ui,
                "Evening Tea",
                Some("Open a shared social conversation"),
                None,
                false,
                None,
                p,
            ) {
                actions.push(Action::NewConversation);
                ui.close();
            }
            if has_open_work {
                ui.add_space(2.0_f32);
                design::divider_h(ui);
                ui.add_space(2.0_f32);
                if let Some(wid) = invite_work {
                    if paint_top_menu_item(
                        ui,
                        "Invite persona to work…",
                        Some("Bring a colleague into active work"),
                        None,
                        false,
                        None,
                        p,
                    ) {
                        actions.push(Action::InviteToWork {
                            work: Some(wid.to_owned()),
                            persona: None,
                        });
                        ui.close();
                    }
                }
                if paint_top_menu_item(
                    ui,
                    "Amend active brief",
                    Some("Revise the current work brief"),
                    None,
                    false,
                    None,
                    p,
                ) {
                    actions.push(Action::AmendBrief);
                    ui.close();
                }
            }
        });
}

fn top_menu_frame(ui: &Ui, p: theme::Palette) -> egui::Frame {
    egui::Frame::popup(ui.style())
        .fill(p.panel)
        .stroke(Stroke::new(1.0_f32, p.hairline))
        .corner_radius(egui::CornerRadius::same(9))
        .inner_margin(egui::Margin::same(6))
        .shadow(p.elevated_shadow())
}

fn paint_top_menu_item(
    ui: &mut Ui,
    title: &str,
    subtitle: Option<&str>,
    trailing: Option<&str>,
    active: bool,
    trailing_accent: Option<Color32>,
    p: theme::Palette,
) -> bool {
    let row_w = ui.available_width().max(196.0_f32);
    let row_h = if subtitle.is_some() { 38.0_f32 } else { 28.0_f32 };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(row_w, row_h), egui::Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, title));
    let hovered = resp.hovered() || resp.has_focus();
    let bg = if hovered {
        p.hover
    } else if active {
        p.wash(p.accent)
    } else {
        Color32::TRANSPARENT
    };
    let effective_bg = if bg == Color32::TRANSPARENT {
        p.panel
    } else {
        bg
    };
    let painter = ui.painter();
    if bg != Color32::TRANSPARENT {
        painter.rect_filled(rect, egui::CornerRadius::same(6), bg);
    }
    if resp.has_focus() {
        painter.rect_stroke(
            rect,
            egui::CornerRadius::same(6),
            Stroke::new(1.0_f32, p.accent),
            egui::StrokeKind::Inside,
        );
    }
    let pad_x = 9.0_f32;
    let mut right_edge = rect.right() - pad_x;
    if let Some(tag) = trailing.filter(|s| !s.is_empty()) {
        let tag_col = trailing_accent
            .map(|c| p.ink_on(c, effective_bg))
            .unwrap_or_else(|| {
                if hovered || active {
                    p.ink_on(p.muted, effective_bg)
                } else {
                    p.muted_subtle()
                }
            });
        let tag_g = egui::WidgetText::from(design::mono_bold(tag, 10.5_f32).color(tag_col))
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::FontSelection::Default,
            );
        let tsz = tag_g.size();
        let ty = if subtitle.is_some() {
            rect.top() + 7.0_f32
        } else {
            rect.center().y - tsz.y * 0.5_f32
        };
        painter.galley(egui::pos2(right_edge - tsz.x, ty), tag_g, tag_col);
        right_edge -= tsz.x + 8.0_f32;
    }
    let text_w = (right_edge - (rect.left() + pad_x)).max(24.0_f32);
    let title_col = if active {
        p.ink_on(p.accent, effective_bg)
    } else {
        p.text
    };
    let title_rt = if active {
        design::semibold(title, 12.5_f32).color(title_col)
    } else {
        design::medium(title, 12.5_f32).color(title_col)
    };
    let title_g = egui::WidgetText::from(title_rt).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        text_w,
        egui::FontSelection::Default,
    );
    let tsz = title_g.size();
    if let Some(sub) = subtitle {
        painter.galley(
            egui::pos2(rect.left() + pad_x, rect.top() + 5.0_f32),
            title_g,
            title_col,
        );
        let sub_col = if hovered || active {
            p.ink_on(p.muted, effective_bg)
        } else {
            p.muted_subtle()
        };
        let sub_g = egui::WidgetText::from(RichText::new(sub).size(11.0_f32).color(sub_col))
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Truncate),
                (rect.width() - pad_x * 2.0_f32).max(24.0_f32),
                egui::FontSelection::Default,
            );
        painter.galley(
            egui::pos2(rect.left() + pad_x, rect.top() + 5.0_f32 + tsz.y + 1.0_f32),
            sub_g,
            sub_col,
        );
    } else {
        painter.galley(
            egui::pos2(rect.left() + pad_x, rect.center().y - tsz.y * 0.5_f32),
            title_g,
            title_col,
        );
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

/// Calm borderless-at-rest vector close (`×`) button used by tool sheet and alert chrome.
fn paint_close_icon_button(ui: &mut Ui, size: f32, tooltip: &str, p: theme::Palette) -> bool {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, tooltip));
    let hovered = resp.hovered() || resp.has_focus();
    let painter = ui.painter();
    if hovered {
        painter.rect_filled(rect, egui::CornerRadius::same(6), p.hover);
    }
    if resp.has_focus() {
        painter.rect_stroke(
            rect,
            egui::CornerRadius::same(6),
            Stroke::new(1.1_f32, p.accent),
            egui::StrokeKind::Inside,
        );
    }
    let fg = if hovered { p.text } else { p.muted };
    let inset = (size * 0.25_f32).clamp(4.5_f32, 6.5_f32);
    theme::paint_icon(painter, rect.shrink(inset), Icon::Close, fg);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip)
        .clicked()
}

/// Calm family section tab in the tool sheet header (real SemiBold active / Medium inactive,
/// borderless at rest when inactive).
fn paint_sheet_family_tab(
    ui: &mut Ui,
    label: &str,
    is_active: bool,
    tone: Color32,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let galley = egui::WidgetText::from(if is_active {
        design::semibold(label, 12.0_f32).color(Color32::PLACEHOLDER)
    } else {
        design::medium(label, 12.0_f32).color(Color32::PLACEHOLDER)
    })
    .into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    let gsz = galley.size();
    let pad_x = 9.0_f32;
    let tab_w = (gsz.x + pad_x * 2.0_f32).ceil();
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(tab_w, 26.0_f32), egui::Sense::click());
    resp.widget_info(|| egui::WidgetInfo::selected(egui::WidgetType::Button, true, is_active, label));
    let hovered = resp.hovered() || resp.has_focus();
    let (fill, ink, stroke) = if is_active {
        let mix = if hovered {
            if dark { 0.24_f32 } else { 0.15_f32 }
        } else if dark {
            0.20_f32
        } else {
            0.12_f32
        };
        let bg = p.panel.lerp_to_gamma(tone, mix);
        let fg = p.ink_on(tone, bg);
        (bg, fg, Stroke::new(0.9_f32, p.border_for(tone)))
    } else if hovered {
        (p.hover, p.text, Stroke::NONE)
    } else {
        (Color32::TRANSPARENT, p.muted, Stroke::NONE)
    };
    let painter = ui.painter();
    if fill != Color32::TRANSPARENT {
        painter.rect(
            rect,
            egui::CornerRadius::same(7),
            fill,
            stroke,
            egui::StrokeKind::Inside,
        );
    }
    if resp.has_focus() {
        painter.rect_stroke(
            rect,
            egui::CornerRadius::same(7),
            Stroke::new(1.1_f32, p.accent),
            egui::StrokeKind::Inside,
        );
    }
    painter.galley(
        egui::pos2(rect.left() + pad_x, rect.center().y - gsz.y * 0.5_f32),
        galley,
        ink,
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

fn sheet_maximize_button(ui: &mut Ui, maximized: bool, size: f32, p: theme::Palette) -> bool {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(size, size), egui::Sense::click());
    let tip = if maximized {
        "Restore sheet size"
    } else {
        "Maximize sheet"
    };
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, tip));
    let hovered = resp.hovered() || resp.has_focus();
    let mask_fill = if hovered { p.hover } else { p.header };
    let fg = if hovered { p.text } else { p.muted };
    let painter = ui.painter();
    if hovered {
        painter.rect_filled(rect, egui::CornerRadius::same(6), p.hover);
    }
    if resp.has_focus() {
        painter.rect_stroke(
            rect,
            egui::CornerRadius::same(6),
            Stroke::new(1.1_f32, p.accent),
            egui::StrokeKind::Inside,
        );
    }
    let c = rect.center();
    if maximized {
        // Restore: overlapping twin window squares.
        let back = egui::Rect::from_center_size(
            egui::pos2(c.x + 1.5_f32, c.y - 1.5_f32),
            egui::vec2(8.0_f32, 7.5_f32),
        );
        let front = egui::Rect::from_center_size(
            egui::pos2(c.x - 1.5_f32, c.y + 1.5_f32),
            egui::vec2(8.0_f32, 7.5_f32),
        );
        painter.rect_stroke(
            back,
            egui::CornerRadius::same(1),
            Stroke::new(1.15_f32, p.muted_subtle()),
            egui::StrokeKind::Inside,
        );
        painter.rect_filled(front, egui::CornerRadius::same(1), mask_fill);
        painter.rect_stroke(
            front,
            egui::CornerRadius::same(1),
            Stroke::new(1.25_f32, fg),
            egui::StrokeKind::Inside,
        );
    } else {
        // Maximize: crisp single studio frame with weighted top bar.
        let box_rect = egui::Rect::from_center_size(c, egui::vec2(10.5_f32, 9.5_f32));
        painter.rect_stroke(
            box_rect,
            egui::CornerRadius::same(1),
            Stroke::new(1.25_f32, fg),
            egui::StrokeKind::Inside,
        );
        painter.line_segment(
            [
                egui::pos2(box_rect.left() + 1.0_f32, box_rect.top() + 2.2_f32),
                egui::pos2(box_rect.right() - 1.0_f32, box_rect.top() + 2.2_f32),
            ],
            Stroke::new(1.3_f32, fg),
        );
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tip)
        .clicked()
}

/// Wraps a legacy `ui.link("← ...")` return hook in a crisp Studio breadcrumb pill
/// while occupying 0px width and 0px height when no return target is active.
pub(super) fn paint_return_pill(
    ui: &mut Ui,
    p: theme::Palette,
    dark: bool,
    render: impl FnOnce(&mut Ui),
) -> bool {
    let bg_slot = ui.painter().add(egui::Shape::Noop);
    let fill = p
        .panel
        .lerp_to_gamma(p.accent, if dark { 0.14_f32 } else { 0.09_f32 });
    let ink = p.ink_on(p.accent, fill);
    let resp = ui
        .scope(|ui| {
            ui.visuals_mut().hyperlink_color = ink;
            ui.style_mut().override_font_id = Some(FontId::new(11.5_f32, theme::font_medium()));
            render(ui);
        })
        .response;
    let r = resp.rect;
    if r.width() > 2.0_f32 && r.height() > 2.0_f32 {
        let pill = r.expand2(egui::vec2(6.0_f32, 2.0_f32));
        ui.painter().set(
            bg_slot,
            egui::Shape::Vec(vec![
                egui::epaint::RectShape::filled(pill, egui::CornerRadius::same(10), fill).into(),
                egui::epaint::RectShape::stroke(
                    pill,
                    egui::CornerRadius::same(10),
                    Stroke::new(0.75_f32, p.border_for(p.accent)),
                    egui::StrokeKind::Inside,
                )
                .into(),
            ]),
        );
        ui.add_space(8.0_f32);
        true
    } else {
        false
    }
}

/// Small rounded, clickable pill used by every region for nodes and states.
pub(crate) fn chip(ui: &mut Ui, text: &str, tone: Color32, selected: bool) -> egui::Response {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let fill = if selected {
        p.selection
    } else {
        p.panel
            .lerp_to_gamma(tone, if dark { 0.10_f32 } else { 0.07_f32 })
    };
    let ink = p.ink_on(tone, fill);
    let label = if selected {
        design::semibold(text, 12.0_f32).color(p.text)
    } else {
        design::medium(text, 12.0_f32).color(ink)
    };
    let button = egui::Button::new(label)
        .fill(fill)
        .stroke(Stroke::new(
            if selected { 1.4_f32 } else { 0.8_f32 },
            ink.gamma_multiply(if selected { 0.9 } else { 0.45 }),
        ))
        .corner_radius(10)
        .wrap_mode(egui::TextWrapMode::Truncate);
    ui.add(button).on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// `12:04` UTC clock for a unix timestamp.
pub(crate) fn clock(ts: i64) -> String {
    format!("{:02}:{:02}", ts.rem_euclid(86400) / 3600, ts.rem_euclid(3600) / 60)
}

fn request_id(reference: &str) -> Option<&str> {
    reference
        .strip_prefix("human_request:")
        .and_then(|rest| rest.rsplit_once('@'))
        .map(|(id, _)| id)
}

fn compact_event_count(n: usize) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 10_000 {
        format!("{}k", n / 1_000)
    } else if n >= 1_000 {
        let tenths = (n + 50) / 100;
        if tenths.is_multiple_of(10) {
            format!("{}k", tenths / 10)
        } else {
            format!("{:.1}k", tenths as f64 / 10.0)
        }
    } else {
        n.to_string()
    }
}

/// Launch a separate Workspaces Folio window while the current workspace runner remains active,
/// preserving the current window's maximized/fullscreen posture and inner dimensions so returning
/// to the Folio never shrinks the user's window.
fn open_library_window_preserving_viewport(
    ctx: &egui::Context,
    operator: &str,
) -> std::io::Result<()> {
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command.arg(format!("--operator={operator}"));
    let zoom = ctx.zoom_factor().max(0.1_f32);
    let content_size = ctx.content_rect().size();
    let (maximized, fullscreen, logical_size) = ctx.input(|i| {
        let vp = i.viewport();
        let pts = vp
            .inner_rect
            .map(|r| r.size())
            .filter(|s| s.x.is_finite() && s.y.is_finite() && s.x >= 320.0_f32 && s.y >= 240.0_f32)
            .unwrap_or(content_size);
        (
            vp.maximized.unwrap_or(false),
            vp.fullscreen.unwrap_or(false),
            egui::vec2(pts.x * zoom, pts.y * zoom),
        )
    });
    if logical_size.x.is_finite()
        && logical_size.y.is_finite()
        && logical_size.x >= 780.0_f32
        && logical_size.y >= 560.0_f32
    {
        command.env(
            "AI_PERSONAS_INHERIT_INNER_SIZE",
            format!("{:.1}x{:.1}", logical_size.x, logical_size.y),
        );
    } else {
        command.env_remove("AI_PERSONAS_INHERIT_INNER_SIZE");
    }
    if maximized {
        command.env("AI_PERSONAS_INHERIT_MAXIMIZED", "1");
    } else {
        command.env_remove("AI_PERSONAS_INHERIT_MAXIMIZED");
    }
    if fullscreen {
        command.env("AI_PERSONAS_INHERIT_FULLSCREEN", "1");
    } else {
        command.env_remove("AI_PERSONAS_INHERIT_FULLSCREEN");
    }
    let mut child = command.spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

pub(super) fn workspace_name(path: &std::path::Path) -> String {
    let leaf = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    if leaf == "state" {
        if let Some(parent) = path.parent().and_then(|p| p.file_name()) {
            return parent.to_string_lossy().into_owned();
        }
    }
    leaf
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colab_idle_repaint_stops_after_leaving_colab_route() {
        assert!(colab_idle_repaint_needed(Some(true), Some("bootstrapping")));
        assert!(colab_idle_repaint_needed(Some(true), Some("Bootstrapping")));
        assert!(!colab_idle_repaint_needed(Some(true), Some("running")));
        assert!(!colab_idle_repaint_needed(Some(true), None));
        // Leaving Colab for Local LLM (`Some(false)`) or non-featured routes (`None`)
        // must never schedule a 1 Hz idle repaint even if stale status said bootstrapping.
        assert!(!colab_idle_repaint_needed(Some(false), Some("bootstrapping")));
        assert!(!colab_idle_repaint_needed(None, Some("bootstrapping")));

        let mut stage = Stage {
            live_route_checked: Some(std::time::Instant::now()),
            booting_colab_checked: Some(std::time::Instant::now()),
            ..Stage::default()
        };
        stage.clear_inactive_colab_route_state();
        assert!(stage.live_colab_state.is_none());
        assert!(stage.live_route_checked.is_none());
        assert!(stage.booting_colab_state.is_none());
        assert!(stage.booting_colab_checked.is_none());
    }

    #[test]
    fn colab_progress_parsers_and_label_clipper() {
        assert_eq!(
            detect_colab_progress_accel("Allocating T4 GPU on Colab"),
            Some("T4 16GB")
        );
        assert_eq!(
            detect_colab_progress_accel("Retrying on L4 24GB after T4 GPU unavailable"),
            Some("L4 24GB")
        );
        assert_eq!(
            extract_colab_progress_timer("Loading weights (647s)"),
            Some("(647s)".to_owned())
        );
        assert_eq!(
            extract_colab_progress_timer("Starting server (20s/150s)"),
            Some("(20s/150s)".to_owned())
        );
        assert_eq!(
            extract_colab_progress_timer("Connecting (attempt 2/3)"),
            Some("(2/3)".to_owned())
        );
        assert_eq!(
            extract_colab_progress_timer("Downloading model shard (31GB)"),
            None
        );
        assert_eq!(
            extract_colab_progress_model("Loading Qwen2.5-72B-Instruct (45s)"),
            Some(design::short_model_badge("Qwen2.5-72B-Instruct"))
        );
        assert_eq!(extract_colab_progress_model("Loading weights (12s)"), None);

        let clipped = clip_colab_progress_pill_label(
            "Starting very long Colab runtime bootstrap sequence",
            Some("(647s)"),
            28,
        );
        assert!(clipped.ends_with("(647s)"));
        assert!(clipped.chars().count() <= 28);
    }
}
