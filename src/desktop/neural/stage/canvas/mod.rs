//! Connected Living Stage Canvas: a calm architectural drafting surface where
//! personas (with left-gutter peer collaboration arcs) flow via live cubic
//! Bézier strands into shared Work & Outcomes cards and onward into the
//! Deliverables stream. Selecting or hovering any node lights up its entire
//! connected lineage while gently softening the rest.
mod delivery_card;
mod delta_stage;
mod edges;
mod persona_card;
mod work_card;

use super::super::{widgets, TEAL};
use super::{
    clock,
    model::{clip, Entry, Node, NowState, PersonaNow, StageModel, WorkNode},
    stream::{self, StreamMonitorState},
    Action, Actions, Focus, View,
};
use crate::desktop::{
    delta::{service::DeltaService, ui::DeltaInspectorState, FileRevisionLedger},
    design, document, theme,
};
use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Margin, Pos2, Rect,
    RichText, Sense, Shape, Stroke, StrokeKind, TextStyle, TextWrapMode, Ui, UiBuilder, Vec2,
    WidgetText,
};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::Arc,
};

const CORAL_ISSUE: Color32 = Color32::from_rgb(237, 133, 130);
const ENSEMBLE_STRIP_H: f32 = 34.0_f32;
const LIVE_STAGE_RESPONSIVE_BREAKPOINT: f32 = 820.0_f32;
const HEADER_H: f32 = 28.0_f32;
const HEADER_GAP: f32 = 8.0_f32;
const COL_INSET_X: f32 = 4.0_f32;
const MIN_COL1_W: f32 = 212.0_f32;
const MIN_COL2_W: f32 = 168.0_f32;
const MIN_COL3_W: f32 = 198.0_f32;
const MIN_GAP1_W: f32 = 26.0_f32;
const MIN_GAP2_W: f32 = 24.0_f32;

/// Primary Stage Canvas layout posture: classic 3-column Graph (default) vs Live Streams grid.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::desktop::neural::stage) enum StageLayoutMode {
    #[default]
    Graph,
    LiveStage,
}

const STAGE_LAYOUT_MODE_ID: &str = "stage-canvas-layout-mode";

pub(in crate::desktop::neural::stage) fn stage_layout_mode(ctx: &egui::Context) -> StageLayoutMode {
    ctx.data(|d| d.get_temp::<StageLayoutMode>(egui::Id::new(STAGE_LAYOUT_MODE_ID)))
        .unwrap_or_default()
}

pub(in crate::desktop::neural::stage) fn set_stage_layout_mode(
    ctx: &egui::Context,
    mode: StageLayoutMode,
) {
    ctx.data_mut(|d| d.insert_temp(egui::Id::new(STAGE_LAYOUT_MODE_ID), mode));
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum LiveStageNarrowTab {
    #[default]
    LiveStreams,
    WorkDeliverables,
}

/// Bounded 1-to-2 frame convergence repaint for scroll-overflow footer flips using
/// `design::update_layout_height_bounded` so layout rounding can never spin.
pub(super) fn request_bounded_overflow_repaint(ctx: &egui::Context, base_id: egui::Id) {
    let guard_id = base_id.with("overflow-repaint-guard");
    let prev = ctx.data(|d| d.get_temp::<f32>(guard_id)).unwrap_or(0.0_f32);
    let next = if prev < 5.0_f32 { 10.0_f32 } else { 0.0_f32 };
    let _ = design::update_layout_height_bounded(ctx, guard_id, next);
}

/// Shared in-place Visual Delta Stage state coordinated across Canvas, Focus Drawer, and Live Dock.
pub(crate) struct StageDeltaView {
    pub expanded: bool,
    pub selected_rev_id: Option<u64>,
    pub persona_filter: Option<String>,
    pub file_filter: Option<String>,
    pub follow_live: bool,
    pub playing: bool,
    pub last_step_at: f64,
    pub inspector: DeltaInspectorState,
}

impl Default for StageDeltaView {
    fn default() -> Self {
        Self {
            expanded: false,
            selected_rev_id: None,
            persona_filter: None,
            file_filter: None,
            follow_live: true,
            playing: false,
            last_step_at: 0.0,
            inspector: Default::default(),
        }
    }
}

impl StageDeltaView {
    pub(crate) fn open_revision(
        &mut self,
        rev_id: u64,
        persona_id: Option<String>,
        expand: bool,
    ) {
        self.selected_rev_id = Some(rev_id);
        self.persona_filter = persona_id;
        self.file_filter = None;
        self.follow_live = false;
        self.playing = false;
        if expand {
            self.expanded = true;
        }
    }

    pub(crate) fn collapse(&mut self) {
        self.expanded = false;
        self.playing = false;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum DeliveryFilter {
    #[default]
    All,
    Verified,
    Issues,
    Unreviewed,
}

#[derive(Default)]
struct LitSet {
    personas: HashSet<String>,
    works: HashSet<String>,
    deliveries: HashSet<String>,
    outcomes: HashSet<String>,
    user: bool,
    empty: bool,
}

impl LitSet {
    fn empty_set() -> Self {
        Self {
            empty: true,
            ..Self::default()
        }
    }

    fn from_nodes(nodes: BTreeSet<Node>) -> Self {
        if nodes.is_empty() {
            return Self::empty_set();
        }
        let mut out = Self {
            empty: false,
            ..Self::default()
        };
        for node in nodes {
            match node {
                Node::Persona(id) => {
                    out.personas.insert(id);
                }
                Node::Work(id) => {
                    out.works.insert(id);
                }
                Node::Delivery(r) => {
                    out.deliveries.insert(r);
                }
                Node::Outcome(r) => {
                    out.outcomes.insert(r);
                }
                Node::User => {
                    out.user = true;
                }
            }
        }
        out
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.empty
    }

    #[inline]
    fn has_persona(&self, id: &str) -> bool {
        self.personas.contains(id)
    }

    #[inline]
    fn has_work(&self, id: &str) -> bool {
        self.works.contains(id)
    }

    #[inline]
    fn has_delivery(&self, reference: &str) -> bool {
        self.deliveries.contains(reference)
    }

    #[inline]
    fn has_outcome(&self, reference: &str) -> bool {
        self.outcomes.contains(reference)
    }
}

struct LitCache {
    records_generation: u64,
    timeline_generation: u64,
    focus: Focus,
    hovered: Option<Node>,
    lit: Arc<LitSet>,
}

struct DeliveryListCache {
    records_generation: u64,
    scope_work: Option<String>,
    delivery_filter: DeliveryFilter,
    focus: Focus,
    total: usize,
    verified: usize,
    issues: usize,
    unreviewed: usize,
    ordered_indices: Arc<Vec<usize>>,
}

struct DeltaSurfaceCache {
    ledger_generation: u64,
    records_generation: u64,
    dark: bool,
    scope_work: Option<String>,
    persona_filter: Option<String>,
    file_filter: Option<String>,
    top_files: Arc<Vec<delta_stage::DeltaFileChipInfo>>,
    filtered_rev_indices: Arc<Vec<usize>>,
}

#[derive(Default)]
pub(crate) struct State {
    pub delivery_filter: DeliveryFilter,
    hovered: Option<Node>,
    pinned_persona: Option<String>,
    live_work_collapsed: bool,
    live_narrow_tab: LiveStageNarrowTab,
    last_delivery_scroll_key: (Focus, DeliveryFilter, Option<String>),
    last_filmstrip_rev_id: Option<u64>,
    last_filmstrip_expanded: bool,
    lit_cache: Option<LitCache>,
    delivery_cache: Option<DeliveryListCache>,
    delta_surface_cache: Option<DeltaSurfaceCache>,
}

struct LayoutMetrics {
    header: Rect,
    body_clip: Rect,
    gutter_x0: f32,
    col1: Rect,
    col2: Rect,
    col3: Rect,
}

impl LayoutMetrics {
    fn min_stage_width(gutter_w: f32) -> f32 {
        gutter_w + MIN_COL1_W + MIN_GAP1_W + MIN_COL2_W + MIN_GAP2_W + MIN_COL3_W
    }

    fn compute(stage: Rect, gutter_w: f32) -> Self {
        let min_stage_w = Self::min_stage_width(gutter_w);
        let avail_w = stage.width().max(min_stage_w);
        let gap1_w = if avail_w >= 820.0_f32 { 38.0_f32 } else { MIN_GAP1_W };
        let gap2_w = if avail_w >= 820.0_f32 { 34.0_f32 } else { MIN_GAP2_W };
        let min_cols_sum = MIN_COL1_W + MIN_COL2_W + MIN_COL3_W;
        let cols_w = (avail_w - gutter_w - gap1_w - gap2_w).max(min_cols_sum);
        let extra = (cols_w - min_cols_sum).max(0.0_f32);
        let col1_w = MIN_COL1_W + extra * 0.42_f32;
        let col2_w = MIN_COL2_W + extra * 0.28_f32;
        let col3_w = (cols_w - col1_w - col2_w).max(MIN_COL3_W);

        let gutter_x0 = stage.left();
        let col1_x0 = gutter_x0 + gutter_w;
        let col1_x1 = col1_x0 + col1_w;
        let col2_x0 = col1_x1 + gap1_w;
        let col2_x1 = col2_x0 + col2_w;
        let col3_x0 = col2_x1 + gap2_w;
        let col3_x1 = col3_x0 + col3_w;

        let header_right = col3_x1.max(stage.right()).max(stage.left() + 1.0_f32);
        let header = Rect::from_min_max(
            pos2(stage.left(), stage.top()),
            pos2(header_right, stage.top() + HEADER_H),
        );
        let body_top = header.bottom() + HEADER_GAP;
        let body_bottom = stage.bottom().max(body_top + 64.0_f32);
        let body_clip = Rect::from_min_max(
            pos2(stage.left(), body_top),
            pos2(header_right, body_bottom),
        );

        Self {
            header,
            body_clip,
            gutter_x0,
            col1: Rect::from_min_max(pos2(col1_x0, body_top), pos2(col1_x1, body_bottom)),
            col2: Rect::from_min_max(pos2(col2_x0, body_top), pos2(col2_x1, body_bottom)),
            col3: Rect::from_min_max(pos2(col3_x0, body_top), pos2(col3_x1, body_bottom)),
        }
    }
}

#[inline]
fn tooltips_allowed(ui: &Ui, view: &View) -> bool {
    !view.dialog_open
        && !view.overlay_open
        && !egui::Popup::is_any_open(ui.ctx())
        && ui.ctx().memory(|m| m.top_modal_layer().is_none())
}

#[inline]
pub(super) fn cmp_ascii_ci(a: &str, b: &str) -> std::cmp::Ordering {
    a.bytes()
        .map(|c| c.to_ascii_lowercase())
        .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
}

#[inline]
fn stage_hover_text(
    resp: egui::Response,
    allow_tooltips: bool,
    tip: impl Into<WidgetText>,
) -> egui::Response {
    if allow_tooltips && resp.hovered() {
        resp.on_hover_text(tip)
    } else {
        resp
    }
}

#[inline]
pub(super) fn stage_hover_text_lazy<T: Into<WidgetText>>(
    resp: egui::Response,
    allow_tooltips: bool,
    build: impl FnOnce() -> T,
) -> egui::Response {
    if allow_tooltips && resp.hovered() {
        resp.on_hover_text(build())
    } else {
        resp
    }
}

/// Paint the Connected Living Stage (or In-Place Visual Delta Stage) into the central panel.
#[allow(clippy::too_many_arguments)]
pub(crate) fn show(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    stream: &StreamMonitorState,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    delta_view: &mut StageDeltaView,
    focus: &mut Focus,
    actions: &mut Actions,
) {
    let p = theme::palette(ui);
    let dark = widgets::palette_is_dark(p);
    let model = view.model;

    let keyboard_free = !view.dialog_open
        && !view.overlay_open
        && !ui.ctx().wants_keyboard_input()
        && !ui.ctx().data(|d| {
            d.get_temp::<bool>(egui::Id::new("studio_prev_wants_kb"))
                .unwrap_or(false)
        })
        && !egui::Popup::is_any_open(ui.ctx())
        && ui.ctx().memory(|m| m.top_modal_layer().is_none());

    let stage_rect = ui.available_rect_before_wrap();

    if model.personas.is_empty() {
        delta_view.playing = false;
        paint_empty_workspace(ui, stage_rect, p, dark, actions);
        ui.expand_to_include_rect(stage_rect);
        return;
    }

    let scoped_works: Vec<&WorkNode> = match view.scope_work {
        Some(wid) => model.works.iter().filter(|w| w.id == wid).collect(),
        None => model.works.iter().collect(),
    };
    let mut scoped_personas: Vec<&PersonaNow> = {
        let persona_display_work = view.scope_work.or(match &*focus {
            Focus::Work(wid) => Some(wid.as_str()),
            _ => None,
        });
        match view.scope_work {
            Some(wid) => {
                let member_ids: HashSet<&str> = model
                    .work(wid)
                    .map(|w| {
                        w.members
                            .iter()
                            .chain(w.invited_members.iter())
                            .map(String::as_str)
                            .collect()
                    })
                    .unwrap_or_default();
                let delivery_owners: HashSet<&str> = model
                    .deliveries
                    .iter()
                    .filter(|d| d.work == wid)
                    .map(|d| d.owner.as_str())
                    .collect();
                model
                    .personas
                    .iter()
                    .filter(|person| {
                        person.work.as_deref() == Some(wid)
                            || person.works.iter().any(|w| w == wid)
                            || member_ids.contains(person.id.as_str())
                            || delivery_owners.contains(person.id.as_str())
                    })
                    .map(|person| model.persona_in_work(&person.id, wid).unwrap_or(person))
                    .collect()
            }
            None => match persona_display_work {
                Some(wid) => model
                    .personas
                    .iter()
                    .map(|person| model.persona_in_work(&person.id, wid).unwrap_or(person))
                    .collect(),
                None => model.personas.iter().collect(),
            },
        }
    };
    // Deterministically sort Stage personas by activity tier so waiting/active participants
    // never get buried behind uninvited hallway (Idle) or Retired personas.
    scoped_personas.sort_by(|a, b| {
        persona_stage_tier(a.state)
            .cmp(&persona_stage_tier(b.state))
            .then_with(|| cmp_ascii_ci(&a.label, &b.label))
            .then_with(|| a.id.cmp(&b.id))
    });

    // Only animate when at least one persona is live or settling (strict 0.0 Hz when idle).
    // Single animation repaint coordinator lives in `stage.rs` — zero redundant repaint here.
    let ui_now = ui.ctx().input(|i| i.time);
    let any_live = scoped_personas.iter().any(|person| person.state.is_live());
    let animating = !design::is_software_gl() && (any_live || stream.is_animating(model, ui_now));
    let time = if animating { ui_now } else { 0.0_f64 };

    if delta_view.expanded {
        delta_stage::paint_expanded_delta_stage(
            ui,
            view,
            state,
            stream,
            ledger,
            delta_service,
            delta_view,
            &scoped_personas,
            stage_rect,
            ui_now,
            time,
            animating,
            keyboard_free,
            focus,
            actions,
            p,
            dark,
        );
        ui.expand_to_include_rect(stage_rect);
        return;
    }

    state.last_filmstrip_expanded = false;
    delta_view.playing = false;

    let mut layout_mode = stage_layout_mode(ui.ctx());
    if let Some(ref pid) = state.pinned_persona {
        if !scoped_personas.iter().any(|pr| pr.id == *pid) {
            state.pinned_persona = None;
        }
    }
    if keyboard_free
        && layout_mode == StageLayoutMode::LiveStage
        && state.pinned_persona.is_some()
        && ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
    {
        state.pinned_persona = None;
    }

    let now_unix = stream::frame_unix_secs(ui.ctx());
    let has_focus = *focus != Focus::None;
    let active_lit = resolve_active_lit_cached(state, view, focus);

    if layout_mode == StageLayoutMode::LiveStage {
        let strip_h = ENSEMBLE_STRIP_H.min(stage_rect.height().max(0.0_f32));
        let strip_rect = Rect::from_min_max(
            stage_rect.min,
            pos2(stage_rect.right(), stage_rect.top() + strip_h),
        );
        let live_body_top = (strip_rect.bottom() + 4.0_f32).min(stage_rect.bottom());
        let live_body_rect =
            Rect::from_min_max(pos2(stage_rect.left(), live_body_top), stage_rect.max);

        layout_mode = paint_ensemble_layout_strip(
            ui,
            view,
            state,
            ledger,
            delta_view,
            &scoped_personas,
            strip_rect,
            layout_mode,
            time,
            animating,
            now_unix,
            focus,
            actions,
            p,
            dark,
        );
        if layout_mode == StageLayoutMode::LiveStage {
            paint_live_stage(
                ui,
                view,
                state,
                stream,
                ledger,
                delta_service,
                delta_view,
                &scoped_personas,
                &scoped_works,
                live_body_rect,
                &active_lit,
                has_focus,
                time,
                animating,
                now_unix,
                focus,
                actions,
                p,
                dark,
            );
            ui.expand_to_include_rect(stage_rect);
            return;
        }
    }

    let body_rect = stage_rect;

    let gutter_w = edges::required_left_gutter_width(ui, view, &scoped_personas);
    let min_stage_w = LayoutMetrics::min_stage_width(gutter_w);

    let mut render_stage = |ui: &mut Ui, canvas_rect: Rect| {
        let layout = LayoutMetrics::compute(canvas_rect, gutter_w);

        // Open Nocturnal Atelier drafting surface: whisper-fine vertical dividers + zero-lag ambient light pools
        paint_atelier_dividers(ui.painter(), &layout, p, dark);
        let ambient_clip = layout.body_clip.intersect(ui.clip_rect());
        let ambient_painter = ui.painter().with_clip_rect(ambient_clip);
        let ambient_slot = (!design::is_software_gl()).then(|| ambient_painter.add(Shape::Noop));

        paint_micro_header(
            ui,
            view,
            ledger,
            delta_view,
            &layout,
            scoped_personas.len(),
            &scoped_works,
            focus,
            actions,
            p,
            dark,
        );

        let mut next_hovered: Option<Node> = None;
        let mut persona_order: Vec<(&str, Rect)> = Vec::with_capacity(scoped_personas.len());
        let mut persona_rects: BTreeMap<&str, Rect> = BTreeMap::new();
        let mut work_rects: BTreeMap<&str, Rect> = BTreeMap::new();
        let mut outcome_anchors: BTreeMap<&str, Pos2> = BTreeMap::new();
        let mut delivery_rects: Vec<(&str, &str, &str, Rect)> = Vec::new();
        let mut social_exchange_rects: Vec<(&str, &str, i64, Rect)> = Vec::new();

        // Column 1: Persona Living Cards (strictly clipped to layout.col1)
        ui.scope_builder(
            UiBuilder::new()
                .id_salt("stage-col1-personas")
                .max_rect(layout.col1)
                .layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| {
                ui.set_clip_rect(ui.clip_rect().intersect(layout.col1));
                persona_card::paint_personas_column(
                    ui,
                    view,
                    stream,
                    ledger,
                    delta_service,
                    delta_view,
                    &scoped_personas,
                    layout.col1,
                    &active_lit,
                    has_focus,
                    state.hovered.as_ref(),
                    time,
                    animating,
                    false,
                    focus,
                    actions,
                    &mut next_hovered,
                    &mut persona_order,
                    &mut persona_rects,
                    p,
                    dark,
                );
            },
        );

        // Column 2: Shared Work & Outcomes Cards (strictly clipped to layout.col2)
        ui.scope_builder(
            UiBuilder::new()
                .id_salt("stage-col2-works")
                .max_rect(layout.col2)
                .layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| {
                ui.set_clip_rect(ui.clip_rect().intersect(layout.col2));
                work_card::paint_works_column(
                    ui,
                    view,
                    &scoped_works,
                    layout.col2,
                    &active_lit,
                    has_focus,
                    state.hovered.as_ref(),
                    time,
                    focus,
                    actions,
                    &mut next_hovered,
                    &mut work_rects,
                    &mut outcome_anchors,
                    p,
                    dark,
                );
            },
        );

        // Column 3: Deliverables & Room Exchanges Stream (strictly clipped to layout.col3)
        ui.scope_builder(
            UiBuilder::new()
                .id_salt("stage-col3-deliveries")
                .max_rect(layout.col3)
                .layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| {
                ui.set_clip_rect(ui.clip_rect().intersect(layout.col3));
                delivery_card::paint_deliveries_column(
                    ui,
                    view,
                    ledger,
                    delta_service,
                    delta_view,
                    scoped_personas.len(),
                    layout.col3,
                    state,
                    &active_lit,
                    has_focus,
                    time,
                    animating,
                    focus,
                    actions,
                    &mut next_hovered,
                    &mut delivery_rects,
                    &mut social_exchange_rects,
                    p,
                    dark,
                );
            },
        );

        // Commit ambient light pools behind active/focused personas and open Work/Tea Hearths
        // in ONE single GPU draw call (zero cost on software GL).
        if let Some(slot) = ambient_slot {
            commit_ambient_light_pools(
                &ambient_painter,
                slot,
                view,
                &scoped_personas,
                &persona_rects,
                &work_rects,
                focus,
                time,
                animating,
                p,
                dark,
            );
        }

        // Live Cubic Bézier Connection Layer + Left-Gutter Peer Collaboration Arcs + Self-Iteration Loops
        let conn_clip = layout.body_clip.intersect(ui.clip_rect());
        let conn_painter = ui.painter().with_clip_rect(conn_clip);
        edges::paint_peer_arcs(
            ui,
            &conn_painter,
            view,
            &layout,
            &scoped_personas,
            &persona_order,
            &active_lit,
            time,
            animating,
            focus,
            actions,
            p,
            dark,
        );
        let mut outcome_ports: Vec<edges::OutcomePort<'_>> = Vec::new();
        let mut work_left_sockets: Vec<edges::WorkTerminalSocket<'_>> = Vec::new();
        let mut work_right_sockets: Vec<edges::WorkTerminalSocket<'_>> = Vec::new();
        let mut persona_has_outgoing: HashSet<&str> = HashSet::new();
        edges::paint_persona_work_strands(
            &conn_painter,
            view,
            &scoped_personas,
            &persona_rects,
            &work_rects,
            &outcome_anchors,
            &mut outcome_ports,
            &mut work_left_sockets,
            &mut persona_has_outgoing,
            &active_lit,
            focus,
            time,
            p,
            dark,
        );
        edges::paint_work_delivery_strands(
            &conn_painter,
            view,
            &work_rects,
            &delivery_rects,
            &mut work_right_sockets,
            &active_lit,
            focus,
            p,
            dark,
        );
        edges::paint_social_exchange_strands(
            &conn_painter,
            view,
            &work_rects,
            &social_exchange_rects,
            &mut work_right_sockets,
            &active_lit,
            time,
            animating,
            p,
            dark,
        );
        edges::paint_anchor_ports(
            &conn_painter,
            view,
            &scoped_personas,
            &persona_rects,
            &persona_has_outgoing,
            &work_rects,
            &outcome_ports,
            &work_left_sockets,
            &work_right_sockets,
            &delivery_rects,
            &social_exchange_rects,
            &active_lit,
            p,
            dark,
        );

        if next_hovered != state.hovered {
            state.hovered = next_hovered;
            ui.ctx().request_repaint();
        }
    };

    if body_rect.width() < min_stage_w {
        // Guarantee mathematically zero card overlap on narrow windows via smooth horizontal pan
        ui.scope_builder(
            UiBuilder::new()
                .id_salt("stage-graph-hscroll-host")
                .max_rect(body_rect)
                .layout(egui::Layout::top_down(Align::Min)),
            |ui| {
                ui.set_clip_rect(ui.clip_rect().intersect(body_rect));
                let scroll_out = egui::ScrollArea::horizontal()
                    .id_salt("stage-canvas-hscroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let h = (body_rect.height() - 10.0_f32).max(180.0_f32);
                        let (virtual_rect, _) =
                            ui.allocate_exact_size(vec2(min_stage_w, h), Sense::hover());
                        render_stage(ui, virtual_rect);
                    });
                let can_scroll_left = scroll_out.state.offset.x > 2.0_f32;
                let can_scroll_right = scroll_out.content_size.x
                    > scroll_out.inner_rect.width() + 2.0_f32
                    && scroll_out.state.offset.x + scroll_out.inner_rect.width()
                        < scroll_out.content_size.x - 2.0_f32;
                if can_scroll_left {
                    paint_stage_hscroll_cue(ui.painter(), scroll_out.inner_rect, true, p);
                }
                if can_scroll_right {
                    paint_stage_hscroll_cue(ui.painter(), scroll_out.inner_rect, false, p);
                }
            },
        );
    } else {
        render_stage(ui, body_rect);
    }

    ui.expand_to_include_rect(stage_rect);
}

fn resolve_active_lit_cached(state: &mut State, view: &View, focus: &Focus) -> Arc<LitSet> {
    let eff_hovered = if *focus == Focus::None {
        state.hovered.as_ref()
    } else {
        None
    };
    let rec_gen = view.model.records_generation;
    let tl_gen = view.model.timeline_generation;
    if let Some(cache) = &state.lit_cache {
        if cache.records_generation == rec_gen
            && cache.timeline_generation == tl_gen
            && cache.focus == *focus
            && cache.hovered.as_ref() == eff_hovered
        {
            return Arc::clone(&cache.lit);
        }
    }
    let lit = if *focus != Focus::None {
        Arc::new(LitSet::from_nodes(view.lit(focus)))
    } else if let Some(node) = eff_hovered {
        Arc::new(LitSet::from_nodes(view.model.neighbors(node)))
    } else {
        Arc::new(LitSet::empty_set())
    };
    state.lit_cache = Some(LitCache {
        records_generation: rec_gen,
        timeline_generation: tl_gen,
        focus: focus.clone(),
        hovered: eff_hovered.cloned(),
        lit: Arc::clone(&lit),
    });
    lit
}

#[inline]
fn persona_stage_tier(state: NowState) -> u8 {
    match state {
        NowState::Thinking | NowState::Acting | NowState::Uncertain | NowState::Ready => 0,
        NowState::Waiting | NowState::Invited | NowState::Paused | NowState::Canceled => 1,
        NowState::Stopped | NowState::Declined | NowState::Departed => 2,
        NowState::Idle => 3,
        NowState::Retired => 4,
    }
}

#[inline]
fn lit_opacity(dark: bool, is_lit: bool, lit_empty: bool, has_focus: bool) -> f32 {
    if lit_empty || is_lit {
        1.0_f32
    } else if has_focus {
        if dark { 0.38_f32 } else { 0.52_f32 }
    } else if dark {
        0.62_f32
    } else {
        0.72_f32
    }
}

/// Nocturnal Atelier open-canvas vertical hairlines (single combined Mesh, faded top & bottom)
/// plus a whisper-fine top rule under the column headers.
fn paint_atelier_dividers(
    painter: &egui::Painter,
    layout: &LayoutMetrics,
    p: theme::Palette,
    dark: bool,
) {
    let top_y = (layout.header.bottom() + 2.5_f32).min(layout.body_clip.top());
    if !layout.body_clip.is_finite()
        || !layout.col1.is_finite()
        || !layout.col2.is_finite()
        || !layout.col3.is_finite()
        || !top_y.is_finite()
    {
        return;
    }
    painter.hline(
        layout.col1.left()..=layout.col3.right(),
        top_y,
        Stroke::new(
            0.75_f32,
            p.hairline
                .gamma_multiply(if dark { 0.42_f32 } else { 0.56_f32 }),
        ),
    );

    let y0 = layout.body_clip.top() + 4.0_f32;
    let y3 = layout.body_clip.bottom() - 4.0_f32;
    let span = y3 - y0;
    if !span.is_finite() || span < 36.0_f32 {
        return;
    }
    let fade = 32.0_f32.min((y3 - y0) * 0.25_f32);
    let y1 = y0 + fade;
    let y2 = y3 - fade;
    let mid_col = p
        .hairline
        .gamma_multiply(if dark { 0.44_f32 } else { 0.60_f32 });
    let half_w = 0.45_f32;

    design::paint_pooled_mesh(painter, 16, 12, |mesh| {
        for x in [
            (layout.col1.right() + layout.col2.left()) * 0.5_f32,
            (layout.col2.right() + layout.col3.left()) * 0.5_f32,
        ] {
            let base = mesh.vertices.len() as u32;
            for &(yy, col) in &[
                (y0, Color32::TRANSPARENT),
                (y1, mid_col),
                (y2, mid_col),
                (y3, Color32::TRANSPARENT),
            ] {
                mesh.colored_vertex(pos2(x - half_w, yy), col);
                mesh.colored_vertex(pos2(x + half_w, yy), col);
            }
            for seg in 0u32..3 {
                let r0 = base + seg * 2;
                let r1 = r0 + 2;
                mesh.add_triangle(r0, r0 + 1, r1 + 1);
                mesh.add_triangle(r0, r1 + 1, r1);
            }
        }
    });
}

/// Append one radial gradient fan (`center_col -> TRANSPARENT`) into a shared `egui::Mesh`.
pub(super) fn append_radial_pool(
    mesh: &mut egui::Mesh,
    center: Pos2,
    rx: f32,
    ry: f32,
    center_col: Color32,
    segments: usize,
) {
    if !(center.x.is_finite()
        && center.y.is_finite()
        && rx.is_finite()
        && ry.is_finite()
        && rx > 2.0_f32
        && ry > 2.0_f32
        && center_col.a() != 0)
    {
        return;
    }
    let steps = segments.max(12);
    let base = mesh.vertices.len() as u32;
    mesh.colored_vertex(center, center_col);
    for i in 0..=steps {
        let a = std::f32::consts::TAU * (i as f32) / (steps as f32);
        let (sa, ca) = a.sin_cos();
        mesh.colored_vertex(
            pos2(center.x + ca * rx, center.y + sa * ry),
            Color32::TRANSPARENT,
        );
    }
    for i in 0..steps as u32 {
        mesh.add_triangle(base, base + 1 + i, base + 2 + i);
    }
}

thread_local! {
    static AMBIENT_MESH_POOL: RefCell<Vec<Arc<egui::Mesh>>> = const { RefCell::new(Vec::new()) };
}

fn build_pooled_ambient_mesh(build: impl FnOnce(&mut egui::Mesh)) -> Arc<egui::Mesh> {
    AMBIENT_MESH_POOL.with(|pool| {
        let mut entries = pool.borrow_mut();
        for entry in entries.iter_mut() {
            if let Some(mesh) = Arc::get_mut(entry) {
                mesh.vertices.clear();
                mesh.indices.clear();
                mesh.texture_id = egui::TextureId::default();
                build(mesh);
                return Arc::clone(entry);
            }
        }
        let mut fresh = egui::Mesh::default();
        fresh.reserve_vertices(128);
        fresh.reserve_triangles(128);
        build(&mut fresh);
        let arc = Arc::new(fresh);
        if entries.len() < 8 {
            entries.push(Arc::clone(&arc));
        }
        arc
    })
}

/// Commit ALL ambient radial light pools (active/focused personas + central Work/Tea Hearth)
/// in ONE single GPU draw call via the pre-reserved `Shape::Noop` slot.
/// Skipped completely on `design::is_software_gl()`.
#[allow(clippy::too_many_arguments)]
fn commit_ambient_light_pools(
    painter: &egui::Painter,
    slot: egui::layers::ShapeIdx,
    view: &View,
    scoped_personas: &[&PersonaNow],
    persona_rects: &BTreeMap<&str, Rect>,
    work_rects: &BTreeMap<&str, Rect>,
    focus: &Focus,
    time: f64,
    animating: bool,
    p: theme::Palette,
    dark: bool,
) {
    let mesh = build_pooled_ambient_mesh(|mesh| {
        // 1. Active / live / focused persona pools
        for &person in scoped_personas {
            let is_selected = matches!(focus, Focus::Persona(id) if id == &person.id);
            if !(person.state.is_live() || is_selected) {
                continue;
            }
            let Some(&rect) = persona_rects.get(person.id.as_str()) else {
                continue;
            };
            let breath = if animating && person.state.is_live() {
                design::organic_breath(time, 4.4_f64, edges::phase_for(&person.id))
            } else {
                0.45_f32
            };
            let hue = view.color(&person.id);
            let peak = if dark {
                if person.state.is_live() {
                    0.085_f32 + 0.035_f32 * breath
                } else {
                    0.065_f32
                }
            } else if person.state.is_live() {
                0.055_f32 + 0.025_f32 * breath
            } else {
                0.045_f32
            };
            append_radial_pool(
                mesh,
                pos2(rect.left() + 44.0_f32, rect.center().y),
                rect.width() * 0.62_f32,
                rect.height().max(90.0_f32) * 0.85_f32,
                hue.gamma_multiply(peak),
                20,
            );
        }

        // 2. Central Work / Evening Tea Hearth ambient pool
        for (&wid, &w_rect) in work_rects {
            let Some(work) = view.model.work(wid) else {
                continue;
            };
            if !work.is_open() && !matches!(focus, Focus::Work(id) if id == wid) {
                continue;
            }
            let hearth_hue = if work.is_social() { p.amber } else { p.blue };
            let breath = if animating {
                design::organic_breath(time, 5.6_f64, edges::phase_for(wid))
            } else {
                0.40_f32
            };
            let peak = if dark {
                0.070_f32 + 0.025_f32 * breath
            } else {
                0.045_f32 + 0.015_f32 * breath
            };
            append_radial_pool(
                mesh,
                w_rect.center(),
                (w_rect.width() * 0.80_f32).max(120.0_f32),
                (w_rect.height().max(110.0_f32) * 0.85_f32).max(100.0_f32),
                hearth_hue.gamma_multiply(peak),
                24,
            );
        }
    });

    if !mesh.indices.is_empty() {
        painter.set(slot, Shape::mesh(mesh));
    }
}

fn paint_stage_hscroll_cue(
    painter: &egui::Painter,
    rect: Rect,
    is_left: bool,
    p: theme::Palette,
) {
    if !rect.is_positive() || !rect.is_finite() {
        return;
    }
    let solid_bg = Color32::from_rgb(p.canvas.r(), p.canvas.g(), p.canvas.b());
    let header_bot = (rect.top() + HEADER_H + 3.0_f32).min(rect.bottom());
    let btn_r = 8.0_f32;
    let badge_c = pos2(
        if is_left {
            rect.left() + 10.0_f32
        } else {
            rect.right() - 10.0_f32
        },
        rect.top() + HEADER_H * 0.5_f32,
    );

    // Header band: solid opaque backing behind the scroll cue button + subtle left/right fade
    // so Col 3 header text or pill edges never collide with or peek past the `›` button.
    let solid_w = 20.0_f32.min(rect.width() * 0.25_f32);
    let hdr_fade_w = 16.0_f32.min((rect.width() - solid_w).max(0.0_f32));
    if solid_w >= 4.0_f32 {
        let (solid_rect, hdr_fade_rect, l_col, r_col) = if is_left {
            let s_right = (rect.left() + solid_w).min(rect.right());
            (
                Rect::from_min_max(
                    pos2(rect.left() - 1.0_f32, rect.top() - 1.0_f32),
                    pos2(s_right, header_bot),
                ),
                Rect::from_min_max(
                    pos2(s_right, rect.top() - 1.0_f32),
                    pos2((s_right + hdr_fade_w).min(rect.right()), header_bot),
                ),
                solid_bg,
                Color32::TRANSPARENT,
            )
        } else {
            let s_left = (rect.right() - solid_w).max(rect.left());
            (
                Rect::from_min_max(
                    pos2(s_left, rect.top() - 1.0_f32),
                    pos2(rect.right() + 1.0_f32, header_bot),
                ),
                Rect::from_min_max(
                    pos2((s_left - hdr_fade_w).max(rect.left()), rect.top() - 1.0_f32),
                    pos2(s_left, header_bot),
                ),
                Color32::TRANSPARENT,
                solid_bg,
            )
        };
        painter.rect_filled(solid_rect, CornerRadius::ZERO, solid_bg);
        if hdr_fade_rect.width() >= 2.0_f32 {
            design::paint_pooled_mesh(painter, 4, 2, |mesh| {
                mesh.colored_vertex(hdr_fade_rect.left_top(), l_col);
                mesh.colored_vertex(hdr_fade_rect.right_top(), r_col);
                mesh.colored_vertex(hdr_fade_rect.right_bottom(), r_col);
                mesh.colored_vertex(hdr_fade_rect.left_bottom(), l_col);
                mesh.add_triangle(0, 1, 2);
                mesh.add_triangle(0, 2, 3);
            });
        }
    }

    // Body band below the header: subtle edge fade hinting horizontal pan availability.
    let fade_w = 24.0_f32.min(rect.width() * 0.14_f32);
    if fade_w >= 8.0_f32 && rect.bottom() > header_bot {
        let fade_rect = if is_left {
            Rect::from_min_max(pos2(rect.left(), header_bot), pos2(rect.left() + fade_w, rect.bottom()))
        } else {
            Rect::from_min_max(pos2(rect.right() - fade_w, header_bot), rect.max)
        };
        let solid = p.canvas.gamma_multiply(0.92_f32);
        let (l_col, r_col) = if is_left {
            (solid, Color32::TRANSPARENT)
        } else {
            (Color32::TRANSPARENT, solid)
        };
        design::paint_pooled_mesh(painter, 4, 2, |mesh| {
            mesh.colored_vertex(fade_rect.left_top(), l_col);
            mesh.colored_vertex(fade_rect.right_top(), r_col);
            mesh.colored_vertex(fade_rect.right_bottom(), r_col);
            mesh.colored_vertex(fade_rect.left_bottom(), l_col);
            mesh.add_triangle(0, 1, 2);
            mesh.add_triangle(0, 2, 3);
        });
    }

    painter.circle_filled(badge_c, btn_r, p.panel);
    painter.circle_stroke(badge_c, btn_r, Stroke::new(0.85_f32, p.border));
    painter.text(
        badge_c,
        Align2::CENTER_CENTER,
        if is_left { "‹" } else { "›" },
        FontId::proportional(12.0_f32),
        p.ink(p.accent),
    );
}

fn paint_empty_workspace(
    ui: &mut Ui,
    stage_rect: Rect,
    p: theme::Palette,
    dark: bool,
    actions: &mut Actions,
) {
    let card_w = stage_rect.width().clamp(240.0_f32, 440.0_f32);
    let height_id = ui.id().with("stage-empty-workspace-h");
    let prev_h = ui
        .ctx()
        .data(|d| d.get_temp::<f32>(height_id))
        .unwrap_or(236.0_f32);
    let top_pad = ((stage_rect.height() - prev_h) * 0.5_f32).max(0.0_f32);
    let left_pad = ((stage_rect.width() - card_w) * 0.5_f32).max(0.0_f32);
    let card_rect = Rect::from_min_max(
        pos2(stage_rect.left() + left_pad, stage_rect.top() + top_pad),
        pos2(
            stage_rect.left() + left_pad + card_w,
            stage_rect
                .bottom()
                .max(stage_rect.top() + top_pad + 1.0_f32),
        ),
    );
    let inner_w = (card_w - 48.0_f32).max(160.0_f32);
    let card = ui.scope_builder(
        UiBuilder::new()
            .id_salt("stage-empty-workspace")
            .max_rect(card_rect)
            .layout(egui::Layout::top_down(egui::Align::Center)),
        |ui| {
            egui::Frame::new()
                .fill(p.panel)
                .stroke(Stroke::new(1.0_f32, p.border))
                .corner_radius(CornerRadius::same(12))
                .shadow(widgets::folio_shadow(dark))
                .inner_margin(Margin::symmetric(24, 22))
                .show(ui, |ui| {
                    ui.set_width(inner_w);
                    ui.vertical_centered(|ui| {
                        // Minimal 3-node architectural flow schematic: [Astrolabe] ──▸ [Work] ──▸ [Deliverable]
                        let schem_w = inner_w.min(256.0_f32);
                        let (schem_rect, _) =
                            ui.allocate_exact_size(vec2(schem_w, 46.0_f32), Sense::hover());
                        paint_empty_stage_schematic(ui.painter(), schem_rect, p, dark);
                        ui.add_space(8.0_f32);

                        ui.label(design::safe_display("Living Stage", 26.0_f32, p.text));
                        ui.add_space(4.0_f32);
                        ui.add(
                            egui::Label::new(
                                RichText::new("Create a persona, then give it a brief to see work, reasoning, and deliverables flow here.")
                                    .size(12.5_f32)
                                    .color(p.muted),
                            )
                            .wrap(),
                        );
                        ui.add_space(14.0_f32);
                        let btn_pad_x = ui.spacing().button_padding.x * 2.0_f32 + 2.0_f32;
                        let btn_gap = 8.0_f32;
                        let persona_w = (WidgetText::from(design::semibold("+ Persona", 13.5_f32))
                            .into_galley(
                                ui,
                                Some(TextWrapMode::Extend),
                                f32::INFINITY,
                                TextStyle::Button,
                            )
                            .size()
                            .x
                            + btn_pad_x)
                            .ceil();
                        let brief_w = (WidgetText::from("+ Brief")
                            .into_galley(
                                ui,
                                Some(TextWrapMode::Extend),
                                f32::INFINITY,
                                TextStyle::Button,
                            )
                            .size()
                            .x
                            + btn_pad_x)
                            .ceil();
                        let tea_w = (WidgetText::from("+ Evening Tea")
                            .into_galley(
                                ui,
                                Some(TextWrapMode::Extend),
                                f32::INFINITY,
                                TextStyle::Button,
                            )
                            .size()
                            .x
                            + btn_pad_x)
                            .ceil();
                        let row_w = persona_w + btn_gap + brief_w + btn_gap + tea_w;
                        let row_h = ui.spacing().interact_size.y;
                        ui.allocate_ui_with_layout(
                            vec2(row_w.min(inner_w), row_h),
                            egui::Layout::left_to_right(Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = btn_gap;
                                if ui
                                    .allocate_ui_with_layout(
                                        vec2(persona_w, row_h),
                                        egui::Layout::centered_and_justified(
                                            egui::Direction::LeftToRight,
                                        ),
                                        |ui| theme::primary_btn(ui, "+ Persona"),
                                    )
                                    .inner
                                    .clicked()
                                {
                                    actions.push(Action::NewPersona);
                                }
                                if ui
                                    .add_sized(
                                        [brief_w, row_h],
                                        egui::Button::new("+ Brief")
                                            .wrap_mode(TextWrapMode::Extend),
                                    )
                                    .on_hover_cursor(CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    actions.push(Action::NewBrief);
                                }
                                if ui
                                    .add_sized(
                                        [tea_w, row_h],
                                        egui::Button::new("+ Evening Tea")
                                            .wrap_mode(TextWrapMode::Extend),
                                    )
                                    .on_hover_cursor(CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    actions.push(Action::NewConversation);
                                }
                            },
                        );
                    });
                })
        },
    );
    let resp_rect = card.inner.response.rect;
    design::specimen_card_chrome(ui.painter(), resp_rect, 12.0_f32, Some(p.accent), p, dark);
    let actual_h = resp_rect.height();
    let _ = design::update_layout_height_bounded(ui.ctx(), height_id, actual_h);
}

fn paint_empty_stage_schematic(
    painter: &egui::Painter,
    rect: Rect,
    p: theme::Palette,
    dark: bool,
) {
    let cy = rect.center().y;
    let node_s = 34.0_f32;
    let left_c = pos2(rect.left() + node_s * 0.5_f32 + 4.0_f32, cy);
    let mid_c = pos2(rect.center().x, cy);
    let right_c = pos2(rect.right() - node_s * 0.5_f32 - 4.0_f32, cy);

    let paint_well = |center: Pos2, tone: Color32| -> Rect {
        let r = Rect::from_center_size(center, Vec2::splat(node_s));
        let fill = p.plinth.lerp_to_gamma(tone, if dark { 0.14_f32 } else { 0.08_f32 });
        painter.rect_filled(r, CornerRadius::same(8), fill);
        painter.rect_stroke(r, CornerRadius::same(8), Stroke::new(0.9_f32, p.border_for(tone)), StrokeKind::Inside);
        r
    };

    // Bridges: [Astrolabe] ──▸ [Work] ──▸ [Deliverable]
    for (x0, x1, tone) in [
        (left_c.x + node_s * 0.5_f32 + 4.0_f32, mid_c.x - node_s * 0.5_f32 - 4.0_f32, TEAL),
        (mid_c.x + node_s * 0.5_f32 + 4.0_f32, right_c.x - node_s * 0.5_f32 - 4.0_f32, p.accent),
    ] {
        if x1 > x0 + 8.0_f32 {
            let col = p.ink(tone).gamma_multiply(0.55_f32);
            painter.circle_filled(pos2(x0, cy), 1.8_f32, col);
            painter.line_segment([pos2(x0 + 2.0_f32, cy), pos2(x1 - 5.0_f32, cy)], Stroke::new(1.0_f32, col));
            edges::paint_right_arrowhead(painter, pos2(x1, cy), 5.0_f32, 2.4_f32, col);
        }
    }

    // Node 1: Miniature Optical Astrolabe
    let _r1 = paint_well(left_c, TEAL);
    let teal_ink = p.ink(TEAL);
    painter.circle_stroke(left_c, 9.5_f32, Stroke::new(0.9_f32, teal_ink.gamma_multiply(0.55_f32)));
    let diamond = vec![
        pos2(left_c.x, left_c.y - 6.5_f32),
        pos2(left_c.x + 5.2_f32, left_c.y),
        pos2(left_c.x, left_c.y + 6.5_f32),
        pos2(left_c.x - 5.2_f32, left_c.y),
    ];
    painter.add(Shape::convex_polygon(diamond, teal_ink.gamma_multiply(0.28_f32), Stroke::new(1.0_f32, teal_ink)));
    painter.circle_filled(left_c, 1.8_f32, teal_ink);

    // Node 2: Work & Outcomes Prism
    let r2 = paint_well(mid_c, p.accent);
    let acc_ink = p.ink(p.accent);
    let box_r = r2.shrink(7.0_f32);
    painter.rect_stroke(box_r, CornerRadius::same(3), Stroke::new(1.0_f32, acc_ink.gamma_multiply(0.75_f32)), StrokeKind::Inside);
    painter.line_segment([pos2(box_r.left() + 4.0_f32, mid_c.y - 3.0_f32), pos2(box_r.right() - 4.0_f32, mid_c.y - 3.0_f32)], Stroke::new(1.3_f32, acc_ink));
    painter.line_segment([pos2(box_r.left() + 4.0_f32, mid_c.y + 2.5_f32), pos2(box_r.right() - 7.0_f32, mid_c.y + 2.5_f32)], Stroke::new(1.0_f32, acc_ink.gamma_multiply(0.65_f32)));

    // Node 3: Deliverable Folio Sheet
    let _r3 = paint_well(right_c, theme::GREEN);
    let grn_ink = p.ink(theme::GREEN);
    let sh = Rect::from_center_size(right_c, vec2(15.0_f32, 18.0_f32));
    painter.add(Shape::line(
        vec![
            pos2(sh.left(), sh.bottom()),
            pos2(sh.left(), sh.top()),
            pos2(sh.right() - 4.5_f32, sh.top()),
            pos2(sh.right(), sh.top() + 4.5_f32),
            pos2(sh.right(), sh.bottom()),
            pos2(sh.left(), sh.bottom()),
        ],
        Stroke::new(1.05_f32, grn_ink.gamma_multiply(0.85_f32)),
    ));
    painter.add(Shape::line(
        vec![
            pos2(right_c.x - 3.2_f32, right_c.y + 1.5_f32),
            pos2(right_c.x - 0.8_f32, right_c.y + 4.0_f32),
            pos2(right_c.x + 3.8_f32, right_c.y - 1.5_f32),
        ],
        Stroke::new(1.3_f32, grn_ink),
    ));
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_tracked_col_header(
    ui: &Ui,
    painter: &egui::Painter,
    left_x: f32,
    max_right_x: f32,
    cy: f32,
    candidates: &[&str],
    p: theme::Palette,
) {
    let text_avail = (max_right_x - left_x).max(0.0_f32);
    if text_avail < 20.0_f32 {
        return;
    }
    let eyebrow_font = FontId::monospace(10.5_f32);
    let shape = |text: &str| {
        WidgetText::from(
            RichText::new(text)
                .font(eyebrow_font.clone())
                .color(p.muted)
                .extra_letter_spacing(1.0_f32),
        )
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small)
    };
    let chosen = candidates
        .iter()
        .find_map(|&cand| {
            let g = shape(cand);
            (g.size().x.ceil() + 1.0_f32 <= text_avail).then_some(g)
        })
        .or_else(|| {
            candidates.last().map(|&fallback| {
                WidgetText::from(
                    RichText::new(fallback)
                        .font(eyebrow_font)
                        .color(p.muted)
                        .extra_letter_spacing(1.0_f32),
                )
                .into_galley(
                    ui,
                    Some(TextWrapMode::Truncate),
                    text_avail,
                    TextStyle::Small,
                )
            })
        });
    if let Some(galley) = chosen {
        let gh = galley.size().y;
        painter.galley(pos2(left_x, cy - gh * 0.5_f32), galley, p.muted);
    }
}

/// Returns the social (Evening Tea) work(s) driving Column 3's `"ROOM EXCHANGES"` mode
/// when scoped to an Evening Tea room, or when all open works on Stage are social and
/// no formal deliverables exist.
pub(super) fn social_room_mode_works<'a>(view: &View<'a>) -> Option<Vec<&'a WorkNode>> {
    let model = view.model;
    if let Some(wid) = view.scope_work {
        let w = model.work(wid)?;
        let has_deliveries = model.deliveries.iter().any(|d| d.work == wid);
        if w.is_social() && !has_deliveries {
            return Some(vec![w]);
        }
        return None;
    }
    if !model.deliveries.is_empty() {
        return None;
    }
    let open_works: Vec<&WorkNode> = model.works.iter().filter(|w| w.is_open()).collect();
    if !open_works.is_empty() && open_works.iter().all(|w| w.is_social()) {
        Some(open_works)
    } else {
        None
    }
}

/// Collect newest-first fellowship exchanges (`message`, `reply`, `user_message`,
/// `invitation_response`) for the given Evening Tea room(s).
pub(super) fn collect_social_room_exchanges<'a>(
    model: &'a StageModel,
    social_works: &[&WorkNode],
    max_items: usize,
) -> Vec<&'a Entry> {
    let is_exchange = |e: &Entry| {
        matches!(
            e.kind.as_str(),
            "message" | "reply" | "user_message" | "invitation_response"
        )
    };
    let mut seen_seqs: HashSet<i64> = HashSet::new();
    let mut out: Vec<&'a Entry> = Vec::new();
    for w in social_works {
        if let Some(seqs) = model.recent_by_work.get(&w.id) {
            for &seq in seqs {
                if seen_seqs.insert(seq) {
                    if let Some(entry) = model.entry(seq) {
                        if is_exchange(entry) {
                            out.push(entry);
                        }
                    }
                }
            }
        }
        if let Some(seqs) = model.recent_dialogue_by_work.get(&w.id) {
            for &seq in seqs {
                if seen_seqs.insert(seq) {
                    if let Some(entry) = model.entry(seq) {
                        if is_exchange(entry) {
                            out.push(entry);
                        }
                    }
                }
            }
        }
    }
    out.sort_by_key(|e| std::cmp::Reverse(e.seq));
    out.truncate(max_items);
    out
}

#[allow(clippy::too_many_arguments)]
fn paint_micro_header(
    ui: &mut Ui,
    view: &View,
    ledger: &FileRevisionLedger,
    delta_view: &mut StageDeltaView,
    layout: &LayoutMetrics,
    persona_count: usize,
    scoped_works: &[&WorkNode],
    focus: &mut Focus,
    actions: &mut Actions,
    p: theme::Palette,
    dark: bool,
) {
    let cy = layout.header.center().y;
    let allow_tooltips = tooltips_allowed(ui, view);
    let visible_right = ui.clip_rect().right();
    let has_right_hscroll_cue = layout.header.right() > visible_right + 2.0_f32;
    let hscroll_label_limit = if has_right_hscroll_cue {
        visible_right - 18.0_f32 - 8.0_f32
    } else {
        f32::INFINITY
    };
    let hscroll_cover_x = if has_right_hscroll_cue {
        visible_right - 20.0_f32
    } else {
        f32::INFINITY
    };

    let c1_left = layout.col1.left() + COL_INSET_X;
    let c1_right = layout.col1.right() - COL_INSET_X;
    let c2_left = layout.col2.left() + COL_INSET_X;
    let c2_right = layout.col2.right() - COL_INSET_X;
    let c3_left = layout.col3.left() + COL_INSET_X;
    let c3_right = layout.col3.right() - COL_INSET_X;

    let social_mode_works = social_room_mode_works(view);
    let (col3_full, col3_base, col3_short_cnt, col3_short) =
        if let Some(ref social_works) = social_mode_works {
            let listed_count = collect_social_room_exchanges(view.model, social_works, 24).len();
            let exchange_count = social_works
                .iter()
                .map(|w| w.social_exchange_count)
                .sum::<usize>()
                .max(listed_count);
            let full = if exchange_count > 0 {
                format!("ROOM EXCHANGES · {exchange_count}")
            } else {
                "ROOM EXCHANGES".to_owned()
            };
            let short_cnt = if exchange_count > 0 {
                format!("EXCHANGES · {exchange_count}")
            } else {
                "EXCHANGES".to_owned()
            };
            (full, "ROOM EXCHANGES", short_cnt, "EXCHANGES")
        } else {
            let delivery_count = match view.scope_work {
                Some(wid) => view
                    .model
                    .deliveries
                    .iter()
                    .filter(|d| d.work == wid)
                    .count(),
                None => view.model.deliveries.len(),
            };
            let full = if delivery_count > 0 {
                format!("DELIVERABLES · {delivery_count}")
            } else {
                "DELIVERABLES".to_owned()
            };
            let short_cnt = if delivery_count > 0 {
                format!("OUTPUTS · {delivery_count}")
            } else {
                "OUTPUTS".to_owned()
            };
            (full, "DELIVERABLES", short_cnt, "OUTPUTS")
        };
    const COL3_TITLE_PILL_GAP: f32 = 14.0_f32;
    let col3_title_w = WidgetText::from(
        RichText::new(&col3_full)
            .font(FontId::monospace(10.5_f32))
            .extra_letter_spacing(1.0_f32),
    )
    .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small)
    .size()
    .x
    .ceil();
    let col3_short_w = WidgetText::from(
        RichText::new(&col3_short_cnt)
            .font(FontId::monospace(10.5_f32))
            .extra_letter_spacing(1.0_f32),
    )
    .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small)
    .size()
    .x
    .ceil();
    let col3_title_reserve = col3_title_w + COL3_TITLE_PILL_GAP;
    let col3_short_reserve = col3_short_w + COL3_TITLE_PILL_GAP;

    // Right-aligned calm control pills first, keeping generous space for column medallions & titles.
    let mut right_x = c3_right;
    let has_focus = *focus != Focus::None;
    let has_scope = view.scope_work.is_some();
    let has_other_pills = has_focus || has_scope;
    let narrow_col3 = layout.col3.width() < 260.0_f32;
    let very_narrow_col3 = layout.col3.width() < 218.0_f32;

    let rev_n = match view.scope_work {
        Some(wid) => ledger.work_revision_count(wid),
        None => ledger.revisions.len(),
    };
    if rev_n > 0 && right_x - c3_left > 120.0_f32 {
        let delta_galley = if !has_other_pills && !narrow_col3 {
            let solo_delta = if rev_n == 1 {
                "Δ 1 change ↗".to_owned()
            } else {
                format!("Δ {rev_n} changes ↗")
            };
            let (g, w) = shape_header_pill(ui, &solo_delta);
            if (right_x - c3_left) >= col3_title_reserve + w {
                g
            } else {
                shape_header_pill(ui, &format!("Δ {rev_n} ↗")).0
            }
        } else {
            shape_header_pill(ui, &format!("Δ {rev_n} ↗")).0
        };
        if let Some(res) = paint_header_pill_galley(
            ui,
            right_x,
            cy,
            delta_galley,
            TEAL,
            "Open In-Place Visual Delta Stage",
            "stage-open-delta-stage",
            allow_tooltips,
            hscroll_cover_x,
            p,
            dark,
        ) {
            if res.clicked {
                let focus_persona = match &*focus {
                    Focus::Persona(pid) if ledger.persona_revision_count(pid) > 0 => {
                        Some(pid.clone())
                    }
                    _ => None,
                };
                delta_view.persona_filter = focus_persona;
                delta_view.file_filter = None;
                delta_view.follow_live = true;
                delta_view.playing = false;
                delta_view.expanded = true;
            }
            right_x = res.rect.left() - 5.0_f32;
        }
    }
    if has_focus {
        let rem_full = right_x - c3_left - col3_title_reserve;
        let rem_short = right_x - c3_left - col3_short_reserve;
        let esc_candidates: &[&str] = &["Clear focus · Esc", "Clear · Esc", "Esc"];
        let esc_galley = if !very_narrow_col3 {
            esc_candidates
                .iter()
                .find_map(|&lbl| {
                    let (g, w) = shape_header_pill(ui, lbl);
                    (w <= rem_full).then_some(g)
                })
                .or_else(|| {
                    esc_candidates.iter().find_map(|&lbl| {
                        let (g, w) = shape_header_pill(ui, lbl);
                        (w <= rem_short).then_some(g)
                    })
                })
                .unwrap_or_else(|| shape_header_pill(ui, "Esc").0)
        } else {
            shape_header_pill(ui, "Esc").0
        };
        if let Some(res) = paint_header_pill_galley(
            ui,
            right_x,
            cy,
            esc_galley,
            p.muted,
            "Clear focus and reveal the full Stage (Esc)",
            "stage-clear-focus",
            allow_tooltips,
            hscroll_cover_x,
            p,
            dark,
        ) {
            if res.clicked {
                *focus = Focus::None;
            }
            right_x = res.rect.left() - 5.0_f32;
        }
    } else if let Some(wid) = view.scope_work {
        let rem_full = right_x - c3_left - col3_title_reserve;
        let rem_short = right_x - c3_left - col3_short_reserve;
        let scope_candidates: &[&str] = &["All works", "All"];
        let scope_galley = scope_candidates
            .iter()
            .find_map(|&lbl| {
                let (g, w) = shape_header_pill(ui, lbl);
                (w <= rem_full).then_some(g)
            })
            .or_else(|| {
                scope_candidates.iter().find_map(|&lbl| {
                    let (g, w) = shape_header_pill(ui, lbl);
                    (w <= rem_short).then_some(g)
                })
            })
            .unwrap_or_else(|| shape_header_pill(ui, "All").0);
        let scope_title = view.model.work_title(wid);
        let scope_tip = format!(
            "Scoped to \"{}\" — click or press Esc to return to All works",
            clip(scope_title, 72)
        );
        if let Some(res) = paint_header_pill_galley(
            ui,
            right_x,
            cy,
            scope_galley,
            TEAL,
            &scope_tip,
            "stage-clear-scope",
            allow_tooltips,
            hscroll_cover_x,
            p,
            dark,
        ) {
            if res.clicked {
                actions.push(Action::SetScope(None));
            }
            right_x = res.rect.left() - 5.0_f32;
        }
    }

    // Compact "+ Persona" and optional "Streams" action pills right-aligned inside column 1's header.
    let add_lbl = if layout.col1.width() < 236.0_f32 { "+" } else { "+ Persona" };
    let (add_galley, add_pill_w) = shape_header_pill(ui, add_lbl);
    let mut col1_right_limit = if layout.col1.width() >= add_pill_w + 88.0_f32 {
        if let Some(res) = paint_header_pill_galley(
            ui,
            c1_right,
            cy,
            add_galley,
            p.accent,
            "Create a new persona",
            "stage-add-persona",
            allow_tooltips,
            hscroll_cover_x,
            p,
            dark,
        ) {
            if res.clicked {
                actions.push(Action::NewPersona);
            }
            res.rect.left() - 6.0_f32
        } else {
            c1_right
        }
    } else {
        c1_right
    };
    let (streams_galley, streams_pill_w) = shape_header_pill(ui, "Streams");
    if col1_right_limit - c1_left >= streams_pill_w + 104.0_f32 {
        if let Some(res) = paint_header_pill_galley(
            ui,
            col1_right_limit,
            cy,
            streams_galley,
            p.muted,
            "Switch Stage to full Live Streams grid",
            "stage-switch-live-streams",
            allow_tooltips,
            hscroll_cover_x,
            p,
            dark,
        ) {
            if res.clicked {
                set_stage_layout_mode(ui.ctx(), StageLayoutMode::LiveStage);
                ui.ctx().request_repaint();
            }
            col1_right_limit = res.rect.left() - 5.0_f32;
        }
    }

    let header_clip = layout.header.intersect(ui.clip_rect());
    let painter = ui.painter().with_clip_rect(header_clip);

    // Crisp tracked uppercase monospace column titles (PERSONAS · N, WORK · N, DELIVERABLES · N)
    let col1_full = if persona_count > 0 {
        format!("PERSONAS · {persona_count}")
    } else {
        "PERSONAS".to_owned()
    };
    paint_tracked_col_header(
        ui,
        &painter,
        c1_left,
        col1_right_limit,
        cy,
        &[col1_full.as_str(), "PERSONAS"],
        p,
    );

    let work_count = scoped_works.len();
    let social_count = scoped_works.iter().filter(|w| w.is_social()).count();
    let task_count = work_count.saturating_sub(social_count);
    if work_count > 0 && social_count == work_count {
        let col2_full = format!("EVENING TEA · {work_count}");
        let col2_short = format!("TEA · {work_count}");
        paint_tracked_col_header(
            ui,
            &painter,
            c2_left,
            c2_right,
            cy,
            &[col2_full.as_str(), "EVENING TEA", col2_short.as_str(), "TEA"],
            p,
        );
    } else if social_count > 0 && task_count > 0 {
        let col2_full = format!("WORK & TEA · {work_count}");
        let col2_short = format!("WORK · {work_count}");
        paint_tracked_col_header(
            ui,
            &painter,
            c2_left,
            c2_right,
            cy,
            &[col2_full.as_str(), "WORK & TEA", col2_short.as_str(), "WORK"],
            p,
        );
    } else {
        let col2_full = if work_count > 0 {
            format!("WORK · {work_count}")
        } else {
            "WORK".to_owned()
        };
        paint_tracked_col_header(
            ui,
            &painter,
            c2_left,
            c2_right,
            cy,
            &[col2_full.as_str(), "WORK"],
            p,
        );
    }

    // DELIVERABLES / ROOM EXCHANGES header (with clean breathing room left of pills and hscroll cue)
    let col3_clip_right = header_clip.right().min(hscroll_label_limit);
    let col3_header_clip = Rect::from_min_max(
        header_clip.min,
        pos2(col3_clip_right.max(header_clip.left()), header_clip.bottom()),
    );
    let col3_painter = ui.painter().with_clip_rect(col3_header_clip);
    let has_col3_pills = right_x < c3_right;
    let col3_max_x = (if has_col3_pills {
        right_x - 7.0_f32
    } else {
        c3_right
    })
    .min(col3_clip_right);
    paint_tracked_col_header(
        ui,
        &col3_painter,
        c3_left,
        col3_max_x,
        cy,
        &[
            col3_full.as_str(),
            col3_base,
            col3_short_cnt.as_str(),
            col3_short,
        ],
        p,
    );
}

struct PillResult {
    rect: Rect,
    clicked: bool,
}

fn shape_header_pill(ui: &Ui, label: &str) -> (Arc<egui::Galley>, f32) {
    let galley = WidgetText::from(design::medium(label, 10.8_f32))
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
    let w = galley.size().x + 14.0_f32;
    (galley, w)
}

#[allow(clippy::too_many_arguments)]
fn paint_header_pill(
    ui: &mut Ui,
    right_edge: f32,
    cy: f32,
    label: &str,
    tone: Color32,
    tip: &str,
    id_salt: &str,
    allow_tooltips: bool,
    p: theme::Palette,
    dark: bool,
) -> Option<PillResult> {
    let (galley, _) = shape_header_pill(ui, label);
    paint_header_pill_galley(
        ui,
        right_edge,
        cy,
        galley,
        tone,
        tip,
        id_salt,
        allow_tooltips,
        f32::INFINITY,
        p,
        dark,
    )
}

#[allow(clippy::too_many_arguments)]
fn paint_header_pill_galley(
    ui: &mut Ui,
    right_edge: f32,
    cy: f32,
    galley: Arc<egui::Galley>,
    tone: Color32,
    tip: &str,
    id_salt: &str,
    allow_tooltips: bool,
    hscroll_cover_x: f32,
    p: theme::Palette,
    dark: bool,
) -> Option<PillResult> {
    let gsz = galley.size();
    let pill_w = gsz.x + 14.0_f32;
    let pill_h = (gsz.y + 5.0_f32).clamp(18.0_f32, HEADER_H);
    let rect = Rect::from_min_size(pos2(right_edge - pill_w, cy - pill_h * 0.5_f32), vec2(pill_w, pill_h));
    if rect.left() < ui.clip_rect().left() {
        return None;
    }
    if rect.left() >= hscroll_cover_x {
        return Some(PillResult { rect, clicked: false });
    }
    let resp = stage_hover_text(
        ui.interact(rect, ui.id().with(id_salt), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand),
        allow_tooltips,
        tip,
    );
    let is_subtle = tone == p.muted;
    let fill = if is_subtle {
        if resp.hovered() {
            p.panel.lerp_to_gamma(p.hover, if dark { 0.65_f32 } else { 0.55_f32 })
        } else {
            p.canvas.lerp_to_gamma(p.panel, if dark { 0.68_f32 } else { 0.75_f32 })
        }
    } else if resp.hovered() {
        p.panel
            .lerp_to_gamma(tone, if dark { 0.24_f32 } else { 0.14_f32 })
    } else {
        widgets::dual_wash(p, dark, tone)
    };
    let ink = if is_subtle {
        if resp.hovered() { p.text } else { p.muted }
    } else {
        p.ink_on(tone, fill)
    };
    let clip = if hscroll_cover_x.is_finite() {
        ui.clip_rect().intersect(Rect::from_min_max(
            ui.clip_rect().min,
            pos2(
                hscroll_cover_x.max(ui.clip_rect().left()),
                ui.clip_rect().bottom(),
            ),
        ))
    } else {
        ui.clip_rect()
    };
    let painter = ui.painter().with_clip_rect(clip);
    painter.rect_filled(rect, CornerRadius::same(10), fill);
    let border_col = if is_subtle {
        if resp.hovered() {
            p.border
        } else {
            p.hairline.gamma_multiply(if dark { 0.72_f32 } else { 0.85_f32 })
        }
    } else {
        ink.gamma_multiply(if resp.hovered() { 0.78_f32 } else { 0.42_f32 })
    };
    painter.rect_stroke(
        rect,
        CornerRadius::same(10),
        Stroke::new(0.85_f32, border_col),
        StrokeKind::Inside,
    );
    painter.galley(
        pos2(rect.center().x - gsz.x * 0.5_f32, rect.center().y - gsz.y * 0.5_f32),
        galley,
        ink,
    );
    Some(PillResult { rect, clicked: resp.clicked() })
}


// ── Stream-First Live Stage Canvas (`StageLayoutMode::LiveStage`) ───────────

#[inline]
fn is_live_stream_spotlight(person: &PersonaNow) -> bool {
    person.state.is_live()
        || matches!(person.state, NowState::Ready | NowState::Uncertain)
        || person.active_workcell.is_some()
        || [
            person.live_reasoning.as_deref(),
            person.live_reply.as_deref(),
            person.live_peer_text.as_deref(),
            person.live_draft.as_deref(),
        ]
        .into_iter()
        .flatten()
        .any(|s| !s.trim().is_empty())
}

fn live_stage_status_spec(person: &PersonaNow, hue: Color32, p: theme::Palette) -> (&'static str, Color32) {
    match person.state {
        NowState::Acting => {
            if person
                .live_reply
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            {
                ("Composing", theme::GREEN)
            } else {
                ("Acting", TEAL)
            }
        }
        NowState::Thinking => {
            let has_reply = person
                .live_reply
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
                || matches!(
                    person.active_phase_detail.as_deref(),
                    Some("Streaming response" | "Composing")
                );
            if has_reply {
                return ("Composing", theme::GREEN);
            }
            let has_peer = person
                .live_peer_text
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
                || person.live_peer_target.is_some()
                || person.active_phase_detail.as_deref() == Some("To Peer");
            if person.call_stage == "tool" || person.tool.is_some() {
                ("Acting", TEAL)
            } else if has_peer {
                ("To Peer", p.blue)
            } else {
                ("Thinking", p.purple)
            }
        }
        NowState::Ready => ("Ready", theme::GREEN),
        NowState::Uncertain => ("Uncertain", CORAL_ISSUE),
        NowState::Waiting => ("Waiting", p.amber),
        NowState::Paused => ("Paused", p.amber),
        NowState::Canceled => ("Canceled", CORAL_ISSUE),
        NowState::Invited => ("Invited", hue),
        NowState::Stopped => ("Asleep", p.muted),
        NowState::Declined => ("Declined", p.muted),
        NowState::Departed => ("Departed", p.muted),
        NowState::Idle => ("Quiet", p.muted),
        NowState::Retired => ("Retired", p.muted),
    }
}

fn format_compact_elapsed(started_at: Option<i64>, now_unix: i64) -> Option<String> {
    let start = started_at.filter(|&ts| ts > 0)?;
    if now_unix <= 0 {
        return None;
    }
    let secs = (now_unix - start).max(0);
    if secs >= 3600 {
        Some(format!("{}:{:02}:{:02}", secs / 3600, (secs % 3600) / 60, secs % 60))
    } else {
        Some(format!("{}:{:02}", secs / 60, secs % 60))
    }
}

fn compact_epoch_badge_width(ui: &Ui, epoch: u64) -> f32 {
    let label = format!("E{epoch}");
    let g = WidgetText::from(design::mono_bold(&label, 9.2_f32)).into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    (g.size().x + 8.0_f32).ceil()
}

fn live_status_badge_width(ui: &Ui, label: &str) -> f32 {
    let g = WidgetText::from(design::semibold(label, 9.6_f32)).into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    (g.size().x + 10.0_f32).ceil()
}

/// Computes how much horizontal room `person.label` may consume inside a card
/// header's `Sides::shrink_left()` LHS without pushing trailing epoch/status
/// (and optional workcell) badges onto the RHS controls.
fn live_header_lhs_name_budget(
    avail_after_sigil: f32,
    spacing_x: f32,
    epoch_w: f32,
    status_w: f32,
    workcell_w: Option<f32>,
) -> (f32, bool, bool) {
    let avail = avail_after_sigil.max(1.0_f32);
    let min_name_w = 36.0_f32;
    let mut reserve = 0.0_f32;
    let show_epoch = avail >= min_name_w + epoch_w + spacing_x;
    if show_epoch {
        reserve += epoch_w + spacing_x;
    }
    let show_status = avail >= min_name_w + reserve + status_w + spacing_x;
    if show_status {
        reserve += status_w + spacing_x;
    }
    if let Some(wc_w) =
        workcell_w.filter(|&wc_w| avail >= min_name_w + reserve + wc_w + spacing_x)
    {
        reserve += wc_w + spacing_x;
    }
    let name_max_w = (avail - reserve - 1.0_f32).floor().max(1.0_f32);
    (name_max_w, show_epoch, show_status)
}

fn paint_compact_epoch_badge(
    ui: &mut Ui,
    epoch: u64,
    hue: Color32,
    allow_tooltips: bool,
    p: theme::Palette,
    dark: bool,
) {
    let tone = if epoch == 0 || epoch > 1 { p.amber } else { hue };
    let fill = widgets::dual_wash(p, dark, tone);
    let ink = p.ink_on(tone, fill);
    let label = format!("E{epoch}");
    let g = WidgetText::from(design::mono_bold(&label, 9.2_f32).color(ink)).into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    let sz = g.size();
    let (r, resp) = ui.allocate_exact_size(vec2((sz.x + 8.0_f32).ceil(), 15.5_f32), Sense::hover());
    ui.painter().rect(
        r,
        CornerRadius::same(5),
        fill,
        Stroke::new(
            0.75_f32,
            if dark {
                ink.gamma_multiply(0.35_f32)
            } else {
                p.border_for(tone)
            },
        ),
        StrokeKind::Inside,
    );
    ui.painter().galley(
        pos2(r.center().x - sz.x * 0.5_f32, r.center().y - sz.y * 0.5_f32),
        g,
        ink,
    );
    let tip = if epoch == 0 {
        "Unborn seed (Epoch 0) — compass not yet adopted".to_owned()
    } else {
        format!("Adopted compass Epoch {epoch} (E{epoch})")
    };
    let _ = stage_hover_text(resp, allow_tooltips, tip);
}

fn paint_live_status_badge(
    ui: &mut Ui,
    label: &str,
    tone: Color32,
    p: theme::Palette,
    dark: bool,
) {
    let fill = if tone == p.muted {
        p.field
    } else {
        widgets::dual_wash(p, dark, tone)
    };
    let ink = p.ink_on(tone, fill);
    let g = WidgetText::from(design::semibold(label, 9.6_f32).color(ink)).into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    let sz = g.size();
    let (r, _) = ui.allocate_exact_size(vec2((sz.x + 10.0_f32).ceil(), 16.0_f32), Sense::hover());
    ui.painter().rect(
        r,
        CornerRadius::same(7),
        fill,
        Stroke::new(
            0.75_f32,
            if dark {
                ink.gamma_multiply(0.38_f32)
            } else {
                p.border_for(tone)
            },
        ),
        StrokeKind::Inside,
    );
    ui.painter().galley(
        pos2(r.center().x - sz.x * 0.5_f32, r.center().y - sz.y * 0.5_f32),
        g,
        ink,
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_stage_pill_btn(
    ui: &mut Ui,
    label: &str,
    active: bool,
    tone: Color32,
    tip: &str,
    allow_tooltips: bool,
    p: theme::Palette,
    dark: bool,
) -> egui::Response {
    let fill = if active {
        p.panel
            .lerp_to_gamma(tone, if dark { 0.22_f32 } else { 0.14_f32 })
    } else {
        Color32::TRANSPARENT
    };
    let ink = if active {
        p.ink_on(tone, fill)
    } else {
        p.muted
    };
    let stroke = if active {
        Stroke::new(0.85_f32, p.border_for(tone))
    } else {
        Stroke::new(0.75_f32, p.hairline)
    };
    let rt = if active {
        design::semibold(label, 10.2_f32).color(ink)
    } else {
        design::medium(label, 10.2_f32).color(ink)
    };
    let resp = ui
        .add(
            egui::Button::new(rt)
                .small()
                .fill(fill)
                .stroke(stroke)
                .corner_radius(CornerRadius::same(7))
                .min_size(vec2(0.0_f32, 20.0_f32))
                .wrap_mode(TextWrapMode::Extend),
        )
        .on_hover_cursor(CursorIcon::PointingHand);
    stage_hover_text(resp, allow_tooltips, tip)
}

fn paint_layout_mode_toggle(
    ui: &mut Ui,
    current: StageLayoutMode,
    compact: bool,
    allow_tooltips: bool,
    p: theme::Palette,
    dark: bool,
) -> Option<StageLayoutMode> {
    let mut picked: Option<StageLayoutMode> = None;
    let capsule_bg = if dark { p.plinth } else { p.field };
    egui::Frame::new()
        .fill(capsule_bg)
        .stroke(Stroke::new(0.8_f32, p.hairline))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(2, 2))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0_f32;
                let items = [
                    (
                        StageLayoutMode::LiveStage,
                        if compact { "Live" } else { "Live Streams" },
                        "Stream-first Live Stage with generous multi-line thinking & speech wells",
                    ),
                    (
                        StageLayoutMode::Graph,
                        "Graph",
                        "Classic 3-column Bézier topology graph (Personas → Work → Deliverables)",
                    ),
                ];
                for (mode, lbl, tip) in items {
                    let active = current == mode;
                    let fill = if active {
                        p.panel
                            .lerp_to_gamma(p.accent, if dark { 0.22_f32 } else { 0.14_f32 })
                    } else {
                        Color32::TRANSPARENT
                    };
                    let ink = if active {
                        p.ink_on(p.accent, fill)
                    } else {
                        p.muted
                    };
                    let stroke = if active {
                        Stroke::new(0.8_f32, p.border_for(p.accent))
                    } else {
                        Stroke::NONE
                    };
                    let rt = if active {
                        design::semibold(lbl, 10.4_f32).color(ink)
                    } else {
                        design::medium(lbl, 10.4_f32).color(ink)
                    };
                    let resp = ui
                        .add(
                            egui::Button::new(rt)
                                .small()
                                .fill(fill)
                                .stroke(stroke)
                                .corner_radius(CornerRadius::same(6))
                                .min_size(vec2(0.0_f32, 19.0_f32))
                                .wrap_mode(TextWrapMode::Extend),
                        )
                        .on_hover_cursor(CursorIcon::PointingHand);
                    let resp = stage_hover_text(resp, allow_tooltips, tip);
                    if resp.clicked() && !active {
                        picked = Some(mode);
                    }
                }
            });
        });
    picked
}

#[allow(clippy::too_many_arguments)]
fn paint_ensemble_persona_chip(
    ui: &mut Ui,
    person: &PersonaNow,
    hue: Color32,
    active: bool,
    time: f64,
    animating: bool,
    now_unix: i64,
    allow_tooltips: bool,
    p: theme::Palette,
    dark: bool,
) -> egui::Response {
    let is_live = person.state.is_live();
    let is_paused = person.state == NowState::Paused;
    let has_wc = person.active_workcell.is_some();
    let name_short = clip(&person.label, 16);
    let suffix = if has_wc {
        Some("· ACP".to_owned())
    } else if is_live {
        format_compact_elapsed(person.call_started_at, now_unix)
    } else {
        None
    };

    let name_rt = if active || is_live {
        design::semibold(&name_short, 10.5_f32)
    } else {
        design::medium(&name_short, 10.5_f32)
    };
    let name_g = WidgetText::from(name_rt).into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    let suffix_g = suffix.as_deref().map(|s| {
        WidgetText::from(RichText::new(s).monospace().size(9.4_f32)).into_galley(
            ui,
            Some(TextWrapMode::Extend),
            f32::INFINITY,
            TextStyle::Small,
        )
    });

    let pad_x = 8.0_f32;
    let lead_w = 11.0_f32;
    let suffix_w = suffix_g.as_ref().map_or(0.0_f32, |g| g.size().x + 5.0_f32);
    let chip_w = (pad_x * 2.0_f32 + lead_w + name_g.size().x + suffix_w).ceil();
    let chip_h = 22.0_f32;

    let (rect, resp) = ui.allocate_exact_size(vec2(chip_w, chip_h), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let fill = if active {
            p.panel
                .lerp_to_gamma(hue, if dark { 0.22_f32 } else { 0.14_f32 })
        } else if is_live {
            p.panel
                .lerp_to_gamma(hue, if dark { 0.10_f32 } else { 0.06_f32 })
        } else if hovered {
            p.hover.gamma_multiply(0.75_f32)
        } else if dark {
            p.plinth.gamma_multiply(0.70_f32)
        } else {
            p.field
        };
        let border = if active {
            Stroke::new(1.0_f32, p.ink_on(hue, fill))
        } else if is_live {
            Stroke::new(0.85_f32, p.border_for(hue))
        } else if hovered {
            Stroke::new(0.8_f32, p.border)
        } else {
            Stroke::new(0.75_f32, p.hairline)
        };
        let text_col = if active {
            p.ink_on(hue, fill)
        } else if is_live || hovered {
            p.text
        } else {
            p.muted
        };

        let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(rect));
        painter.rect(rect, CornerRadius::same(7), fill, border, StrokeKind::Inside);

        let cy = rect.center().y;
        let x = rect.left() + pad_x;
        if is_paused {
            painter.text(
                pos2(x + 3.0_f32, cy),
                Align2::CENTER_CENTER,
                "⏸",
                FontId::proportional(9.5_f32),
                p.ink_on(p.amber, fill),
            );
        } else {
            let dot_tone = if is_live {
                if has_wc || person.state == NowState::Acting {
                    TEAL
                } else {
                    hue
                }
            } else if matches!(person.state, NowState::Uncertain | NowState::Canceled) {
                CORAL_ISSUE
            } else if person.state == NowState::Waiting {
                p.amber
            } else {
                p.muted
            };
            let dot_col = p.ink_on(dot_tone, fill);
            if is_live {
                let breath = if animating {
                    design::organic_breath(time, 3.0_f64, edges::phase_for(&person.id))
                } else {
                    0.5_f32
                };
                painter.circle_filled(
                    pos2(x + 3.0_f32, cy),
                    4.6_f32,
                    dot_col.gamma_multiply(0.22_f32 + 0.16_f32 * breath),
                );
            }
            painter.circle_filled(pos2(x + 3.0_f32, cy), 2.7_f32, dot_col);
        }
        let text_x = rect.left() + pad_x + lead_w;
        painter.galley(pos2(text_x, cy - name_g.size().y * 0.5_f32), name_g, text_col);

        if let Some(sg) = suffix_g {
            let s_col = if has_wc {
                p.ink_on(TEAL, fill)
            } else {
                p.ink_on(hue, fill).gamma_multiply(0.88_f32)
            };
            painter.galley(
                pos2(rect.right() - pad_x - sg.size().x, cy - sg.size().y * 0.5_f32),
                sg,
                s_col,
            );
        }
    }

    let (st_lbl, _) = live_stage_status_spec(person, hue, p);
    let tip = format!(
        "{} · E{} · {st_lbl}\nClick to expand/pin live stream (click again for grid)",
        person.label, person.epoch
    );
    stage_hover_text(resp.on_hover_cursor(CursorIcon::PointingHand), allow_tooltips, tip)
}

#[allow(clippy::too_many_arguments)]
fn paint_ensemble_layout_strip(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    ledger: &FileRevisionLedger,
    delta_view: &mut StageDeltaView,
    scoped_personas: &[&PersonaNow],
    strip_rect: Rect,
    current_mode: StageLayoutMode,
    time: f64,
    animating: bool,
    now_unix: i64,
    focus: &mut Focus,
    actions: &mut Actions,
    p: theme::Palette,
    dark: bool,
) -> StageLayoutMode {
    if !strip_rect.is_positive() || strip_rect.width() <= COL_INSET_X * 2.0_f32 {
        return current_mode;
    }
    let allow_tooltips = tooltips_allowed(ui, view);
    let mut next_mode = current_mode;
    let mut click_all = false;
    let mut clicked_persona: Option<String> = None;
    let mut open_delta_stage = false;
    let pinned_snapshot = state.pinned_persona.clone();
    let rev_n = match view.scope_work {
        Some(wid) => ledger.work_revision_count(wid),
        None => ledger.revisions.len(),
    };
    let strip_w = strip_rect.width();

    ui.scope_builder(
        UiBuilder::new()
            .id_salt("stage-ensemble-strip")
            .max_rect(strip_rect)
            .layout(egui::Layout::top_down(Align::Min)),
        |ui| {
            ui.set_clip_rect(ui.clip_rect().intersect(strip_rect));
            let inner_rect = Rect::from_min_max(
                pos2(strip_rect.left() + COL_INSET_X, strip_rect.top() + 2.0_f32),
                pos2(strip_rect.right() - COL_INSET_X, (strip_rect.bottom() - 2.0_f32).max(strip_rect.top() + 2.0_f32)),
            );
            ui.scope_builder(
                UiBuilder::new()
                    .id_salt("stage-ensemble-strip-inner")
                    .max_rect(inner_rect)
                    .layout(egui::Layout::left_to_right(Align::Center)),
                |ui| {
                    egui::Sides::new()
                        .height(inner_rect.height().max(22.0_f32))
                        .spacing(8.0_f32)
                        .shrink_left()
                        .show(
                            ui,
                            |ui| {
                                egui::ScrollArea::horizontal()
                                    .id_salt("stage-ensemble-chips-scroll")
                                    .scroll_bar_visibility(
                                        egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                                    )
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        ui.horizontal_centered(|ui| {
                                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                                            let all_active = match current_mode {
                                                StageLayoutMode::LiveStage => pinned_snapshot.is_none(),
                                                StageLayoutMode::Graph => *focus == Focus::None,
                                            };
                                            let all_lbl = format!("All ({})", scoped_personas.len());
                                            if paint_stage_pill_btn(
                                                ui,
                                                &all_lbl,
                                                all_active,
                                                p.accent,
                                                "Show all personas in the ensemble grid",
                                                allow_tooltips,
                                                p,
                                                dark,
                                            )
                                            .clicked()
                                            {
                                                click_all = true;
                                            }

                                            for &person in scoped_personas {
                                                let hue = view.color(&person.id);
                                                let is_chip_active = match current_mode {
                                                    StageLayoutMode::LiveStage => {
                                                        pinned_snapshot.as_deref()
                                                            == Some(person.id.as_str())
                                                    }
                                                    StageLayoutMode::Graph => {
                                                        matches!(focus, Focus::Persona(id) if id == &person.id)
                                                    }
                                                };
                                                if paint_ensemble_persona_chip(
                                                    ui,
                                                    person,
                                                    hue,
                                                    is_chip_active,
                                                    time,
                                                    animating,
                                                    now_unix,
                                                    allow_tooltips,
                                                    p,
                                                    dark,
                                                )
                                                .clicked()
                                                {
                                                    clicked_persona = Some(person.id.clone());
                                                }
                                            }
                                        });
                                    });
                            },
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 5.0_f32;
                                // Rightmost: [Live Streams | Graph] segmented toggle
                                if let Some(picked) = paint_layout_mode_toggle(
                                    ui,
                                    current_mode,
                                    strip_w < 480.0_f32,
                                    allow_tooltips,
                                    p,
                                    dark,
                                ) {
                                    next_mode = picked;
                                }

                                // Contextual compact pills in LiveStage mode (Graph mode shows them in its column header)
                                if current_mode == StageLayoutMode::LiveStage && strip_w >= 540.0_f32 {
                                    if rev_n > 0 {
                                        let delta_lbl = format!("Δ {rev_n} ↗");
                                        if paint_stage_pill_btn(
                                            ui,
                                            &delta_lbl,
                                            false,
                                            TEAL,
                                            "Open In-Place Visual Delta Stage",
                                            allow_tooltips,
                                            p,
                                            dark,
                                        )
                                        .clicked()
                                        {
                                            open_delta_stage = true;
                                        }
                                    }
                                    if view.scope_work.is_some()
                                        && paint_stage_pill_btn(
                                            ui,
                                            "All works",
                                            false,
                                            TEAL,
                                            "Clear work scope and show all works",
                                            allow_tooltips,
                                            p,
                                            dark,
                                        )
                                        .clicked()
                                    {
                                        actions.push(Action::SetScope(None));
                                    }
                                    if strip_w >= 680.0_f32
                                        && paint_stage_pill_btn(
                                            ui,
                                            "+ Persona",
                                            false,
                                            p.accent,
                                            "Create a new persona",
                                            allow_tooltips,
                                            p,
                                            dark,
                                        )
                                        .clicked()
                                    {
                                        actions.push(Action::NewPersona);
                                    }
                                }
                            },
                        );
                },
            );
        },
    );

    // Subtle hairline separating the Ensemble & Layout Strip from the Stage body
    ui.painter().hline(
        (strip_rect.left() + COL_INSET_X)..=(strip_rect.right() - COL_INSET_X),
        strip_rect.bottom(),
        Stroke::new(
            0.75_f32,
            p.hairline
                .gamma_multiply(if dark { 0.48_f32 } else { 0.62_f32 }),
        ),
    );

    if next_mode != current_mode {
        set_stage_layout_mode(ui.ctx(), next_mode);
    }
    if open_delta_stage {
        let focus_persona = match &*focus {
            Focus::Persona(pid) if ledger.persona_revision_count(pid) > 0 => Some(pid.clone()),
            _ => None,
        };
        delta_view.persona_filter = focus_persona;
        delta_view.file_filter = None;
        delta_view.follow_live = true;
        delta_view.playing = false;
        delta_view.expanded = true;
    }
    if click_all {
        state.pinned_persona = None;
        if next_mode == StageLayoutMode::Graph {
            *focus = Focus::None;
        }
    } else if let Some(pid) = clicked_persona {
        match next_mode {
            StageLayoutMode::LiveStage => {
                if state.pinned_persona.as_deref() == Some(pid.as_str()) {
                    state.pinned_persona = None;
                } else {
                    state.pinned_persona = Some(pid.clone());
                    *focus = Focus::Persona(pid);
                }
            }
            StageLayoutMode::Graph => {
                if matches!(focus, Focus::Persona(cur) if *cur == pid) {
                    *focus = Focus::None;
                } else {
                    *focus = Focus::Persona(pid);
                }
            }
        }
    }

    next_mode
}

#[allow(clippy::too_many_arguments)]
fn paint_live_stage<'a>(
    ui: &mut Ui,
    view: &View<'a>,
    state: &mut State,
    stream: &StreamMonitorState,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    delta_view: &mut StageDeltaView,
    scoped_personas: &[&'a PersonaNow],
    scoped_works: &[&'a WorkNode],
    body_rect: Rect,
    active_lit: &LitSet,
    has_focus: bool,
    time: f64,
    animating: bool,
    now_unix: i64,
    focus: &mut Focus,
    actions: &mut Actions,
    p: theme::Palette,
    dark: bool,
) {
    if !body_rect.is_positive() {
        return;
    }
    let allow_tooltips = tooltips_allowed(ui, view);
    let mut next_hovered: Option<Node> = None;

    let canvas_w = body_rect.width();
    if canvas_w < LIVE_STAGE_RESPONSIVE_BREAKPOINT {
        // Responsive narrow mode: clean [Live Streams | Work & Deliverables] switch bar
        let tab_bar_h = 26.0_f32;
        let tab_rect = Rect::from_min_max(
            body_rect.min,
            pos2(body_rect.right(), (body_rect.top() + tab_bar_h).min(body_rect.bottom())),
        );
        let pane_rect = Rect::from_min_max(
            pos2(body_rect.left(), (tab_rect.bottom() + 4.0_f32).min(body_rect.bottom())),
            body_rect.max,
        );
        let active_n = scoped_personas
            .iter()
            .filter(|pr| is_live_stream_spotlight(pr))
            .count();
        let deliv_n = match view.scope_work {
            Some(wid) => view
                .model
                .deliveries
                .iter()
                .filter(|d| d.work == wid)
                .count(),
            None => view.model.deliveries.len(),
        };

        ui.scope_builder(
            UiBuilder::new()
                .id_salt("stage-live-narrow-tabs")
                .max_rect(tab_rect)
                .layout(egui::Layout::left_to_right(Align::Center)),
            |ui| {
                ui.add_space(COL_INSET_X);
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                let streams_lbl = if active_n > 0 {
                    format!("Live Streams ({active_n} live)")
                } else {
                    format!("Live Streams ({})", scoped_personas.len())
                };
                if paint_stage_pill_btn(
                    ui,
                    &streams_lbl,
                    state.live_narrow_tab == LiveStageNarrowTab::LiveStreams,
                    if active_n > 0 { TEAL } else { p.accent },
                    "Show live multi-line persona streams",
                    allow_tooltips,
                    p,
                    dark,
                )
                .clicked()
                {
                    state.live_narrow_tab = LiveStageNarrowTab::LiveStreams;
                }
                let wd_lbl = if deliv_n > 0 {
                    format!("Work & Deliverables ({deliv_n})")
                } else {
                    "Work & Deliverables".to_owned()
                };
                if paint_stage_pill_btn(
                    ui,
                    &wd_lbl,
                    state.live_narrow_tab == LiveStageNarrowTab::WorkDeliverables,
                    p.accent,
                    "Show active Work outcomes and Deliverables",
                    allow_tooltips,
                    p,
                    dark,
                )
                .clicked()
                {
                    state.live_narrow_tab = LiveStageNarrowTab::WorkDeliverables;
                }
            },
        );

        match state.live_narrow_tab {
            LiveStageNarrowTab::LiveStreams => {
                paint_live_streams_pane(
                    ui,
                    view,
                    state,
                    stream,
                    scoped_personas,
                    pane_rect,
                    time,
                    animating,
                    now_unix,
                    allow_tooltips,
                    focus,
                    actions,
                    &mut next_hovered,
                    p,
                    dark,
                );
            }
            LiveStageNarrowTab::WorkDeliverables => {
                paint_work_deliverables_pane(
                    ui,
                    view,
                    state,
                    ledger,
                    delta_service,
                    delta_view,
                    scoped_personas.len(),
                    scoped_works,
                    pane_rect,
                    active_lit,
                    has_focus,
                    time,
                    animating,
                    allow_tooltips,
                    focus,
                    actions,
                    &mut next_hovered,
                    p,
                    dark,
                );
            }
        }
    } else {
        // Desktop 2-column split: Left LIVE STREAMS (~64%) | Right WORK & DELIVERABLES (~36%, 280..=440px)
        let col_gap = 12.0_f32;
        let right_w = (canvas_w * 0.36_f32).clamp(280.0_f32, 440.0_f32);
        let left_w = (canvas_w - right_w - col_gap).max(320.0_f32);

        let left_rect = Rect::from_min_max(
            body_rect.min,
            pos2(body_rect.left() + left_w, body_rect.bottom()),
        );
        let right_rect = Rect::from_min_max(
            pos2(left_rect.right() + col_gap, body_rect.top()),
            body_rect.max,
        );

        // Whisper-fine faded Atelier vertical divider between columns
        let div_x = (left_rect.right() + right_rect.left()) * 0.5_f32;
        let y0 = body_rect.top() + 4.0_f32;
        let y3 = body_rect.bottom() - 4.0_f32;
        if y3 - y0 >= 36.0_f32 {
            let fade = 28.0_f32.min((y3 - y0) * 0.22_f32);
            let mid_col = p
                .hairline
                .gamma_multiply(if dark { 0.46_f32 } else { 0.62_f32 });
            design::paint_pooled_mesh(ui.painter(), 8, 6, |mesh| {
                for &(yy, col) in &[
                    (y0, Color32::TRANSPARENT),
                    (y0 + fade, mid_col),
                    (y3 - fade, mid_col),
                    (y3, Color32::TRANSPARENT),
                ] {
                    mesh.colored_vertex(pos2(div_x - 0.45_f32, yy), col);
                    mesh.colored_vertex(pos2(div_x + 0.45_f32, yy), col);
                }
                for seg in 0u32..3 {
                    let r0 = seg * 2;
                    let r1 = r0 + 2;
                    mesh.add_triangle(r0, r0 + 1, r1 + 1);
                    mesh.add_triangle(r0, r1 + 1, r1);
                }
            });
        }

        paint_live_streams_pane(
            ui,
            view,
            state,
            stream,
            scoped_personas,
            left_rect,
            time,
            animating,
            now_unix,
            allow_tooltips,
            focus,
            actions,
            &mut next_hovered,
            p,
            dark,
        );

        paint_work_deliverables_pane(
            ui,
            view,
            state,
            ledger,
            delta_service,
            delta_view,
            scoped_personas.len(),
            scoped_works,
            right_rect,
            active_lit,
            has_focus,
            time,
            animating,
            allow_tooltips,
            focus,
            actions,
            &mut next_hovered,
            p,
            dark,
        );
    }

    if next_hovered != state.hovered {
        state.hovered = next_hovered;
        ui.ctx().request_repaint();
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_live_streams_pane<'a>(
    ui: &mut Ui,
    view: &View<'a>,
    state: &mut State,
    stream: &StreamMonitorState,
    scoped_personas: &[&'a PersonaNow],
    pane_rect: Rect,
    time: f64,
    animating: bool,
    now_unix: i64,
    allow_tooltips: bool,
    focus: &mut Focus,
    actions: &mut Actions,
    next_hovered: &mut Option<Node>,
    p: theme::Palette,
    dark: bool,
) {
    if !pane_rect.is_positive() || pane_rect.width() <= COL_INSET_X * 2.0_f32 {
        return;
    }

    let pinned_id = state.pinned_persona.clone();
    if let Some(ref pid) = pinned_id {
        if let Some(&person) = scoped_personas.iter().find(|pr| pr.id == *pid) {
            let mut unpin = false;
            ui.scope_builder(
                UiBuilder::new()
                    .id_salt("stage-live-pinned-host")
                    .max_rect(pane_rect)
                    .layout(egui::Layout::top_down(Align::Min)),
                |ui| {
                    ui.set_clip_rect(ui.clip_rect().intersect(pane_rect));
                    let inner = Rect::from_min_max(
                        pos2(pane_rect.left() + COL_INSET_X, pane_rect.top() + 2.0_f32),
                        pos2(
                            (pane_rect.right() - COL_INSET_X)
                                .max(pane_rect.left() + COL_INSET_X + 1.0_f32),
                            (pane_rect.bottom() - 2.0_f32).max(pane_rect.top() + 3.0_f32),
                        ),
                    );
                    unpin = paint_pinned_live_stream_card(
                        ui,
                        view,
                        stream,
                        person,
                        inner,
                        time,
                        animating,
                        now_unix,
                        allow_tooltips,
                        focus,
                        next_hovered,
                        p,
                        dark,
                    );
                },
            );
            if unpin {
                state.pinned_persona = None;
            }
            return;
        }
    }

    // Partition into active/streaming spotlight personas and quiet/resting personas.
    let mut active_personas: Vec<&'a PersonaNow> = Vec::new();
    let mut resting_personas: Vec<&'a PersonaNow> = Vec::new();
    for &person in scoped_personas {
        if is_live_stream_spotlight(person) {
            active_personas.push(person);
        } else {
            resting_personas.push(person);
        }
    }
    // Stable sort for active cards: live first, then deterministic name/id so slots never jump mid-stream.
    active_personas.sort_by(|a, b| {
        (!a.state.is_live())
            .cmp(&!b.state.is_live())
            .then_with(|| cmp_ascii_ci(&a.label, &b.label))
            .then_with(|| a.id.cmp(&b.id))
    });

    let live_count = active_personas.iter().filter(|pr| pr.state.is_live()).count();
    let total_bps: f32 = active_personas
        .iter()
        .filter(|pr| pr.state.is_live())
        .filter_map(|pr| stream.trace(&pr.id))
        .map(|t| t.bytes_per_sec)
        .filter(|v| v.is_finite() && *v > 0.0_f32)
        .sum();

    let hdr_h = 22.0_f32;
    let hdr_rect = Rect::from_min_max(
        pos2(pane_rect.left() + COL_INSET_X, pane_rect.top()),
        pos2(
            (pane_rect.right() - COL_INSET_X).max(pane_rect.left() + 80.0_f32),
            (pane_rect.top() + hdr_h).min(pane_rect.bottom()),
        ),
    );
    let scroll_rect = Rect::from_min_max(
        pos2(pane_rect.left(), (hdr_rect.bottom() + 4.0_f32).min(pane_rect.bottom())),
        pane_rect.max,
    );

    // Eyebrow header for LIVE STREAMS column
    {
        let title_full = if live_count > 0 {
            format!("LIVE STREAMS · {live_count} ACTIVE")
        } else if !active_personas.is_empty() {
            format!("LIVE STREAMS · {}", active_personas.len())
        } else if scoped_personas.is_empty() {
            "LIVE STREAMS".to_owned()
        } else {
            format!("LIVE STREAMS · {} QUIET", scoped_personas.len())
        };
        let mut right_limit = hdr_rect.right();
        if total_bps >= 1.0_f32 {
            let rate_lbl = stream::format_rate(total_bps);
            let fill = widgets::dual_wash(p, dark, TEAL);
            let ink = p.ink_on(TEAL, fill);
            let rg = WidgetText::from(design::mono_bold(&rate_lbl, 9.4_f32).color(ink))
                .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
            let rw = (rg.size().x + 10.0_f32).ceil();
            if hdr_rect.width() >= rw + 110.0_f32 {
                let rr = Rect::from_min_size(
                    pos2(hdr_rect.right() - rw, hdr_rect.center().y - 8.0_f32),
                    vec2(rw, 16.0_f32),
                );
                let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(hdr_rect));
                painter.rect(
                    rr,
                    CornerRadius::same(7),
                    fill,
                    Stroke::new(0.75_f32, p.border_for(TEAL)),
                    StrokeKind::Inside,
                );
                painter.galley(
                    pos2(rr.center().x - rg.size().x * 0.5_f32, rr.center().y - rg.size().y * 0.5_f32),
                    rg,
                    ink,
                );
                right_limit = rr.left() - 8.0_f32;
            }
        }
        let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(hdr_rect));
        paint_tracked_col_header(
            ui,
            &painter,
            hdr_rect.left(),
            right_limit,
            hdr_rect.center().y,
            &[title_full.as_str(), "LIVE STREAMS", "STREAMS"],
            p,
        );
    }

    let mut pin_request: Option<String> = None;

    ui.scope_builder(
        UiBuilder::new()
            .id_salt("stage-live-streams-col")
            .max_rect(scroll_rect)
            .layout(egui::Layout::top_down(Align::Min)),
        |ui| {
            ui.set_clip_rect(ui.clip_rect().intersect(scroll_rect));
            egui::ScrollArea::vertical()
                .id_salt("stage-live-streams-scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let grid_w = (scroll_rect.width() - COL_INSET_X * 2.0_f32 - 8.0_f32).max(200.0_f32);
                    let avail_h = scroll_rect.height().max(220.0_f32);
                    egui::Frame::new()
                        .inner_margin(Margin::symmetric(COL_INSET_X as i8, 0))
                        .show(ui, |ui| {
                            ui.set_min_width(grid_w);
                            ui.set_max_width(grid_w);
                            ui.spacing_mut().item_spacing.y = 9.0_f32;

                            if scoped_personas.is_empty() {
                                ui.add_space(16.0_f32);
                                ui.label(
                                    RichText::new("No personas in this work scope.")
                                        .size(12.5_f32)
                                        .color(p.muted),
                                );
                                if view.scope_work.is_some()
                                    && ui
                                        .small_button("Show all work")
                                        .on_hover_cursor(CursorIcon::PointingHand)
                                        .clicked()
                                {
                                    actions.push(Action::SetScope(None));
                                }
                            }

                            if !active_personas.is_empty() {
                                let col_gap = 10.0_f32;
                                let resting_reserve = if resting_personas.is_empty() {
                                    0.0_f32
                                } else {
                                    108.0_f32
                                };
                                let (cols, body_h) = match active_personas.len() {
                                    1 => (
                                        1usize,
                                        (avail_h - 68.0_f32 - resting_reserve)
                                            .clamp(360.0_f32, 500.0_f32),
                                    ),
                                    2 => {
                                        let cols = if grid_w >= 620.0_f32 { 2 } else { 1 };
                                        let bh = if cols == 2 {
                                            (avail_h - 68.0_f32 - resting_reserve)
                                                .clamp(260.0_f32, 340.0_f32)
                                        } else {
                                            ((avail_h - 148.0_f32) * 0.5_f32)
                                                .clamp(260.0_f32, 340.0_f32)
                                        };
                                        (cols, bh)
                                    }
                                    _ => {
                                        let cols = if grid_w >= 540.0_f32 { 2 } else { 1 };
                                        let bh = ((avail_h - 150.0_f32) * 0.5_f32)
                                            .clamp(220.0_f32, 280.0_f32);
                                        (cols, bh)
                                    }
                                };
                                let card_w = ((grid_w - col_gap * (cols.saturating_sub(1) as f32))
                                    / (cols as f32))
                                    .floor()
                                    .max(200.0_f32);

                                for row in active_personas.chunks(cols) {
                                    let row_has_trail = row.iter().any(|pr| {
                                        stream::format_active_tool_only_chip(pr, 32).is_some()
                                            || !pr.recent_tools.is_empty()
                                    });
                                    let card_h = body_h + if row_has_trail { 66.0_f32 } else { 46.0_f32 };
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = col_gap;
                                        for &person in row {
                                            let this_w = if cols == 1 { grid_w } else { card_w };
                                            if paint_active_stream_grid_card(
                                                ui,
                                                view,
                                                stream,
                                                person,
                                                this_w,
                                                card_h,
                                                time,
                                                animating,
                                                now_unix,
                                                allow_tooltips,
                                                focus,
                                                next_hovered,
                                                p,
                                                dark,
                                            ) {
                                                pin_request = Some(person.id.clone());
                                            }
                                        }
                                    });
                                }
                            }

                            if !resting_personas.is_empty() {
                                if !active_personas.is_empty() {
                                    ui.add_space(2.0_f32);
                                    let (div_r, _) =
                                        ui.allocate_exact_size(vec2(grid_w, 16.0_f32), Sense::hover());
                                    let div_lbl =
                                        format!("RESTING & QUIET · {}", resting_personas.len());
                                    let g = WidgetText::from(
                                        RichText::new(&div_lbl)
                                            .font(FontId::monospace(9.5_f32))
                                            .extra_letter_spacing(0.9_f32)
                                            .color(p.muted),
                                    )
                                    .into_galley(
                                        ui,
                                        Some(TextWrapMode::Extend),
                                        f32::INFINITY,
                                        TextStyle::Small,
                                    );
                                    let cy = div_r.center().y;
                                    let gw = g.size().x;
                                    ui.painter().galley(
                                        pos2(div_r.left(), cy - g.size().y * 0.5_f32),
                                        g,
                                        p.muted,
                                    );
                                    let line_x0 = div_r.left() + gw + 8.0_f32;
                                    if line_x0 < div_r.right() - 8.0_f32 {
                                        ui.painter().line_segment(
                                            [pos2(line_x0, cy), pos2(div_r.right(), cy)],
                                            Stroke::new(0.75_f32, p.hairline.gamma_multiply(0.6_f32)),
                                        );
                                    }
                                }

                                let rest_gap = 8.0_f32;
                                let rest_cols: usize = if grid_w >= 500.0_f32 { 2 } else { 1 };
                                let rest_w = ((grid_w
                                    - rest_gap * (rest_cols.saturating_sub(1) as f32))
                                    / (rest_cols as f32))
                                    .floor()
                                    .max(190.0_f32);
                                // Compact 78px rows below active streams; slightly taller 116px cards
                                // when all personas are quiet so recent responses stay immediately legible.
                                let rest_h = if active_personas.is_empty() {
                                    116.0_f32
                                } else {
                                    80.0_f32
                                };

                                for row in resting_personas.chunks(rest_cols) {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = rest_gap;
                                        for &person in row {
                                            let w = if rest_cols == 1 { grid_w } else { rest_w };
                                            if paint_resting_stream_card(
                                                ui,
                                                view,
                                                person,
                                                w,
                                                rest_h,
                                                allow_tooltips,
                                                focus,
                                                next_hovered,
                                                p,
                                                dark,
                                            ) {
                                                pin_request = Some(person.id.clone());
                                            }
                                        }
                                    });
                                }
                            }

                            ui.add_space(10.0_f32);
                        });
                });
        },
    );

    if let Some(pid) = pin_request {
        state.pinned_persona = Some(pid.clone());
        *focus = Focus::Persona(pid);
    }
}

fn persona_resting_prose(view: &View, person: &PersonaNow, full: bool) -> (Option<String>, String) {
    let eff_work = view.scope_work.or(person.work.as_deref());
    let flow_persona = view.flow.persona_for_scope(&person.id, eff_work);
    let last_resp = flow_persona.and_then(|fp| fp.last_response.as_deref());

    if let Some(resp) = last_resp {
        if let Some(reply) = resp.reply.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let clean = stream::sanitize_multiline_live_preview(&stream::strip_workspace_prefixes(
                reply, view.root,
            ));
            if !clean.is_empty() {
                let ts_hdr = if resp.updated > 0 {
                    Some(format!("LAST RESPONSE · {}", clock(resp.updated)))
                } else if resp.created > 0 {
                    Some(format!("LAST RESPONSE · {}", clock(resp.created)))
                } else {
                    Some("LAST RESPONSE".to_owned())
                };
                return (
                    ts_hdr,
                    if full {
                        clean
                    } else {
                        document::excerpt(&clean, 240)
                    },
                );
            }
        }
        let head = resp.headline.trim();
        if !head.is_empty() {
            let clean = stream::sanitize_multiline_live_preview(&stream::strip_workspace_prefixes(
                head, view.root,
            ));
            if !clean.is_empty() {
                return (Some("LATEST TURN".to_owned()), clean);
            }
        }
    }

    if let Some(next) = person.next_step.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let clean = stream::sanitize_multiline_live_preview(&stream::strip_workspace_prefixes(
            next, view.root,
        ));
        if !clean.is_empty() {
            return (Some("NEXT STEP".to_owned()), clean);
        }
    }
    if let Some(wait) = person.waiting_on.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let clean = stream::sanitize_multiline_live_preview(&stream::strip_workspace_prefixes(
            wait, view.root,
        ));
        if !clean.is_empty() {
            return (Some("WAITING ON".to_owned()), clean);
        }
    }
    if let Some(stance) = person.stance.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let clean = stream::sanitize_multiline_live_preview(&stream::strip_workspace_prefixes(
            stance, view.root,
        ));
        if !clean.is_empty() {
            return (Some("STANCE".to_owned()), clean);
        }
    }
    if !person.doing.trim().is_empty() {
        let clean = stream::sanitize_multiline_live_preview(&stream::strip_workspace_prefixes(
            person.doing.trim(),
            view.root,
        ));
        if !clean.is_empty() {
            return (None, clean);
        }
    }
    if let Some(last) = person.last_line.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let clean = stream::sanitize_multiline_live_preview(&stream::strip_workspace_prefixes(
            last, view.root,
        ));
        if !clean.is_empty() {
            return (None, clean);
        }
    }
    let fallback = match person.state {
        NowState::Paused => person
            .pause_reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|r| format!("Paused · {r}"))
            .unwrap_or_else(|| "Paused cleanly.".to_owned()),
        NowState::Stopped => "Asleep · stopped cleanly.".to_owned(),
        NowState::Invited => "Invited · waiting to weigh the brief.".to_owned(),
        NowState::Idle => "Quiet in the studio hallway.".to_owned(),
        NowState::Retired => "Retired from active work.".to_owned(),
        _ => "Awaiting next turn.".to_owned(),
    };
    (None, fallback)
}

#[allow(clippy::too_many_arguments)]
fn paint_resting_prose_well(
    ui: &mut Ui,
    view: &View,
    person: &PersonaNow,
    hue: Color32,
    well_w: f32,
    well_h: f32,
    scroll_id_salt: impl std::hash::Hash,
    p: theme::Palette,
    dark: bool,
) {
    let (eyebrow, prose_text) = persona_resting_prose(view, person, true);
    let well_bg = if dark { p.plinth } else { p.field };
    let pad_x: i8 = 11;
    let pad_y: i8 = 8;
    let w_in = (well_w - f32::from(pad_x) * 2.0_f32 - 2.0_f32).max(60.0_f32);
    let h_in = (well_h - f32::from(pad_y) * 2.0_f32 - 2.0_f32).max(16.0_f32);
    egui::Frame::new()
        .fill(well_bg)
        .stroke(Stroke::new(0.75_f32, p.hairline))
        .corner_radius(CornerRadius::same(7))
        .inner_margin(Margin::symmetric(pad_x, pad_y))
        .show(ui, |ui| {
            ui.set_width(w_in);
            ui.set_min_height(h_in);
            ui.set_max_height(h_in);
            ui.set_clip_rect(ui.clip_rect().intersect(ui.max_rect()));
            let shown_hdr = (h_in >= 34.0_f32)
                .then_some(eyebrow.as_deref())
                .flatten();
            if let Some(hdr) = shown_hdr {
                ui.add(
                    egui::Label::new(
                        design::mono_bold(hdr, 9.2_f32)
                            .extra_letter_spacing(0.6_f32)
                            .color(p.ink_on(hue, well_bg)),
                    )
                    .truncate()
                    .selectable(false),
                );
                ui.add_space(4.0_f32);
            }
            let scroll_h = if shown_hdr.is_some() {
                (h_in - 18.0_f32).max(12.0_f32)
            } else {
                h_in
            };
            egui::ScrollArea::vertical()
                .id_salt(scroll_id_salt)
                .max_height(scroll_h)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let galley = stream::inline_markdown_galley(
                        ui,
                        &prose_text,
                        theme::BODY_TEXT,
                        stream::ProseBaseStyle::Upright,
                        p.text,
                        well_bg,
                        (w_in - 10.0_f32).max(40.0_f32),
                        p,
                        dark,
                    );
                    ui.add(egui::Label::new(galley).selectable(true));
                });
        });
}

#[allow(clippy::too_many_arguments)]
fn paint_live_card_tool_trail(
    ui: &mut Ui,
    person: &PersonaNow,
    width: f32,
    height: f32,
    allow_tooltips: bool,
    p: theme::Palette,
    dark: bool,
) {
    let active_tool = stream::format_active_tool_only_chip(person, 38);
    let recent: Vec<String> = person
        .recent_tools
        .iter()
        .rev()
        .take(3)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .map(|t| stream::human_tool_verb(t))
        .collect();
    if active_tool.is_none() && recent.is_empty() {
        return;
    }

    ui.allocate_ui_with_layout(
        vec2(width, height),
        egui::Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_width(width);
            ui.set_max_height(height);
            ui.spacing_mut().item_spacing.x = 6.0_f32;
            if let Some((lbl, tip)) = active_tool {
                let tone = if person.tool_queued { p.amber } else { TEAL };
                let fill = widgets::dual_wash(p, dark, tone);
                let ink = p.ink_on(tone, fill);
                let g = WidgetText::from(design::mono_bold(&lbl, 9.2_f32).color(ink)).into_galley(
                    ui,
                    Some(TextWrapMode::Truncate),
                    (width * 0.60_f32).max(80.0_f32),
                    TextStyle::Small,
                );
                let sz = g.size();
                let (r, resp) = ui.allocate_exact_size(
                    vec2((sz.x + 10.0_f32).ceil(), height.min(16.0_f32)),
                    Sense::hover(),
                );
                ui.painter().rect(
                    r,
                    CornerRadius::same(5),
                    fill,
                    Stroke::new(0.75_f32, p.border_for(tone)),
                    StrokeKind::Inside,
                );
                ui.painter().galley(
                    pos2(r.center().x - sz.x * 0.5_f32, r.center().y - sz.y * 0.5_f32),
                    g,
                    ink,
                );
                let _ = stage_hover_text(resp, allow_tooltips, tip);
            }
            if !recent.is_empty() && ui.available_width() >= 48.0_f32 {
                let trail = recent.join(" › ");
                ui.add(
                    egui::Label::new(
                        RichText::new(trail)
                            .monospace()
                            .size(9.4_f32)
                            .color(p.muted),
                    )
                    .truncate()
                    .selectable(false),
                );
            }
        },
    );
}

#[allow(clippy::too_many_arguments)]
fn paint_active_stream_grid_card(
    ui: &mut Ui,
    view: &View,
    stream: &StreamMonitorState,
    person: &PersonaNow,
    card_w: f32,
    card_h: f32,
    time: f64,
    animating: bool,
    now_unix: i64,
    allow_tooltips: bool,
    focus: &mut Focus,
    next_hovered: &mut Option<Node>,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let (slot_id, slot_rect) = ui.allocate_space(vec2(card_w, card_h));
    if !ui.is_rect_visible(slot_rect) {
        let _ = ui.interact(slot_rect, slot_id, Sense::hover());
        return false;
    }

    let hue = view.color(&person.id);
    let is_live = person.state.is_live();
    let selected = matches!(focus, Focus::Persona(id) if id == &person.id);
    let trace = stream.trace(&person.id);
    let live_bps = trace
        .map(|t| t.bytes_per_sec)
        .filter(|b| b.is_finite() && *b > 0.0_f32)
        .unwrap_or(0.0_f32);
    let (status_lbl, status_tone) = live_stage_status_spec(person, hue, p);
    let eff_work = view.scope_work.or(person.work.as_deref());
    let last_response = view
        .flow
        .persona_for_scope(&person.id, eff_work)
        .and_then(|fp| fp.last_response.as_deref());

    let fill = if selected {
        p.panel
            .lerp_to_gamma(hue, if dark { 0.11_f32 } else { 0.06_f32 })
    } else if is_live {
        p.panel
            .lerp_to_gamma(hue, if dark { 0.048_f32 } else { 0.024_f32 })
    } else {
        p.panel
    };
    let border_col = if selected {
        p.ink_on(hue, fill)
    } else if is_live {
        p.border_for(hue)
    } else {
        p.border
    };
    let stroke_w = if selected { 1.4_f32 } else if is_live { 1.1_f32 } else { 0.9_f32 };
    let margin = Margin {
        left: 11,
        right: 9,
        top: 7,
        bottom: 7,
    };
    let inner_w = (card_w - f32::from(margin.left + margin.right) - stroke_w * 2.0_f32).max(140.0_f32);
    let inner_h = (card_h - f32::from(margin.top + margin.bottom) - stroke_w * 2.0_f32).max(80.0_f32);

    let has_trail =
        stream::format_active_tool_only_chip(person, 34).is_some() || !person.recent_tools.is_empty();
    let hdr_h = 24.0_f32;
    let trail_h = if has_trail { 16.0_f32 } else { 0.0_f32 };
    let gap_y = 5.0_f32;
    let well_h = (inner_h - hdr_h - gap_y - if has_trail { trail_h + gap_y } else { 0.0_f32 })
        .max(60.0_f32);

    let mut expand_clicked = false;
    let mut header_clicked = false;

    ui.scope_builder(
        UiBuilder::new()
            .id_salt(("stage-live-stream-card", &person.id))
            .max_rect(slot_rect)
            .layout(egui::Layout::top_down(Align::Min)),
        |ui| {
            ui.set_clip_rect(ui.clip_rect().intersect(slot_rect));
            ui.set_width(card_w);
            ui.set_min_height(card_h);
            ui.set_max_height(card_h);

            let frame_resp = egui::Frame::new()
                .fill(fill)
                .stroke(Stroke::new(stroke_w, border_col))
                .corner_radius(CornerRadius::same(10))
                .shadow(widgets::folio_shadow(dark))
                .inner_margin(margin)
                .show(ui, |ui| {
                    ui.set_width(inner_w);
                    ui.set_min_height(inner_h);
                    ui.set_max_height(inner_h);
                    ui.spacing_mut().item_spacing.y = gap_y;

                    // Header row: Left [Sigil, Name, E{epoch}, Status, Workcell/Model] | Right [⤢, Timer, KB/s, Spark]
                    egui::Sides::new()
                        .height(hdr_h)
                        .spacing(6.0_f32)
                        .shrink_left()
                        .show(
                            ui,
                            |ui| {
                                ui.set_clip_rect(ui.clip_rect().intersect(ui.max_rect()));
                                let spacing_x = 5.0_f32;
                                ui.spacing_mut().item_spacing.x = spacing_x;
                                let (sr, sresp) =
                                    ui.allocate_exact_size(vec2(20.0_f32, 20.0_f32), Sense::click());
                                view.paint_sigil(ui, sr, &person.id);
                                if sresp.on_hover_cursor(CursorIcon::PointingHand).clicked() {
                                    header_clicked = true;
                                }

                                let epoch_w = compact_epoch_badge_width(ui, person.epoch);
                                let status_w = live_status_badge_width(ui, status_lbl);
                                let wc_badge = person.active_workcell.as_ref().map(|wc| {
                                    let wc_lbl = wc.badge_label();
                                    let wc_text = if wc_lbl.trim().is_empty() {
                                        "ACP".to_owned()
                                    } else {
                                        clip(&wc_lbl, 20)
                                    };
                                    let wfill = widgets::dual_wash(p, dark, TEAL);
                                    let wink = p.ink_on(TEAL, wfill);
                                    let wg = WidgetText::from(
                                        design::mono_bold(&wc_text, 9.0_f32).color(wink),
                                    )
                                    .into_galley(
                                        ui,
                                        Some(TextWrapMode::Extend),
                                        f32::INFINITY,
                                        TextStyle::Small,
                                    );
                                    let ww = (wg.size().x + 8.0_f32).ceil();
                                    (wc, wfill, wink, wg, ww)
                                });
                                let (name_max_w, show_epoch, show_status) =
                                    live_header_lhs_name_budget(
                                        ui.available_width(),
                                        spacing_x,
                                        epoch_w,
                                        status_w,
                                        wc_badge.as_ref().map(|(_, _, _, _, ww)| *ww),
                                    );

                                let name_galley = WidgetText::from(
                                    design::semibold(&person.label, 12.8_f32).color(p.text),
                                )
                                .into_galley(
                                    ui,
                                    Some(TextWrapMode::Truncate),
                                    name_max_w,
                                    TextStyle::Body,
                                );
                                let name_resp = ui
                                    .add(egui::Label::new(name_galley).selectable(false))
                                    .interact(Sense::click())
                                    .on_hover_cursor(CursorIcon::PointingHand);
                                if name_resp.clicked() {
                                    header_clicked = true;
                                }

                                if show_epoch {
                                    paint_compact_epoch_badge(
                                        ui,
                                        person.epoch,
                                        hue,
                                        allow_tooltips,
                                        p,
                                        dark,
                                    );
                                }
                                if show_status {
                                    paint_live_status_badge(ui, status_lbl, status_tone, p, dark);
                                }

                                if let Some((wc, wfill, wink, wg, ww)) = wc_badge {
                                    if ui.available_width() >= ww {
                                        let (wr, wresp) = ui.allocate_exact_size(
                                            vec2(ww, 15.5_f32),
                                            Sense::hover(),
                                        );
                                        ui.painter().rect_filled(wr, CornerRadius::same(5), wfill);
                                        ui.painter().galley(
                                            pos2(
                                                wr.center().x - wg.size().x * 0.5_f32,
                                                wr.center().y - wg.size().y * 0.5_f32,
                                            ),
                                            wg,
                                            wink,
                                        );
                                        let _ = stage_hover_text_lazy(
                                            wresp,
                                            allow_tooltips,
                                            || stream::format_workcell_hover_tooltip(wc),
                                        );
                                    }
                                } else {
                                    let raw_model = person
                                        .active_call_model
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .or_else(|| {
                                            let m = person.model.trim();
                                            (!m.is_empty()).then_some(m)
                                        });
                                    if let Some(rm) = raw_model {
                                        let badge = design::short_model_badge(rm);
                                        if !badge.is_empty() {
                                            let mg = WidgetText::from(
                                                RichText::new(&badge)
                                                    .monospace()
                                                    .size(9.0_f32)
                                                    .color(p.muted),
                                            )
                                            .into_galley(
                                                ui,
                                                Some(TextWrapMode::Extend),
                                                f32::INFINITY,
                                                TextStyle::Small,
                                            );
                                            let mw = (mg.size().x + 8.0_f32).ceil();
                                            if ui.available_width() >= mw + 6.0_f32 {
                                                let (mr, mresp) = ui.allocate_exact_size(
                                                    vec2(mw, 15.5_f32),
                                                    Sense::hover(),
                                                );
                                                ui.painter().rect(
                                                    mr,
                                                    CornerRadius::same(5),
                                                    if dark { p.plinth } else { p.field },
                                                    Stroke::new(0.65_f32, p.hairline),
                                                    StrokeKind::Inside,
                                                );
                                                ui.painter().galley(
                                                    pos2(
                                                        mr.center().x - mg.size().x * 0.5_f32,
                                                        mr.center().y - mg.size().y * 0.5_f32,
                                                    ),
                                                    mg,
                                                    p.muted,
                                                );
                                                let tip = if person.provider_route.trim().is_empty() {
                                                    rm.to_owned()
                                                } else {
                                                    format!("{rm} · {}", person.provider_route)
                                                };
                                                let _ = stage_hover_text(mresp, allow_tooltips, tip);
                                            }
                                        }
                                    }
                                }
                            },
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 5.0_f32;
                                // Rightmost: [⤢] expand full-height button
                                if paint_stage_pill_btn(
                                    ui,
                                    "⤢",
                                    false,
                                    hue,
                                    "Expand full-height live stream",
                                    allow_tooltips,
                                    p,
                                    dark,
                                )
                                .clicked()
                                {
                                    expand_clicked = true;
                                }

                                // Elapsed timer
                                if let Some(elapsed) =
                                    stream::format_elapsed_at(person.call_started_at, now_unix)
                                {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(elapsed)
                                                .monospace()
                                                .size(9.6_f32)
                                                .color(p.ink_on(hue, fill)),
                                        )
                                        .extend()
                                        .selectable(false),
                                    );
                                }

                                // Live KB/s throughput or bytes
                                if live_bps >= 1.0_f32 {
                                    let rate_lbl = stream::format_rate(live_bps);
                                    let rfill = widgets::dual_wash(p, dark, TEAL);
                                    let rink = p.ink_on(TEAL, rfill);
                                    let rg = WidgetText::from(
                                        design::mono_bold(&rate_lbl, 9.0_f32).color(rink),
                                    )
                                    .into_galley(
                                        ui,
                                        Some(TextWrapMode::Extend),
                                        f32::INFINITY,
                                        TextStyle::Small,
                                    );
                                    let (rr, _) = ui.allocate_exact_size(
                                        vec2((rg.size().x + 8.0_f32).ceil(), 15.5_f32),
                                        Sense::hover(),
                                    );
                                    ui.painter().rect_filled(rr, CornerRadius::same(5), rfill);
                                    ui.painter().galley(
                                        pos2(
                                            rr.center().x - rg.size().x * 0.5_f32,
                                            rr.center().y - rg.size().y * 0.5_f32,
                                        ),
                                        rg,
                                        rink,
                                    );
                                } else if person.stream_bytes > 0 {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(stream::format_bytes(person.stream_bytes))
                                                .monospace()
                                                .size(9.2_f32)
                                                .color(p.muted),
                                        )
                                        .extend()
                                        .selectable(false),
                                    );
                                }

                                // Micro cadence spark when space allows
                                if card_w >= 320.0_f32 && is_live {
                                    stream::paint_micro_cadence_spark(
                                        ui, trace, person, hue, time, p, dark,
                                    );
                                }
                            },
                        );

                    if has_trail {
                        paint_live_card_tool_trail(
                            ui,
                            person,
                            inner_w,
                            trail_h,
                            allow_tooltips,
                            p,
                            dark,
                        );
                    }

                    // Multi-line live dual-channel well (Thinking + Outward Speech / Workcell)
                    ui.allocate_ui_with_layout(
                        vec2(inner_w, well_h),
                        egui::Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_width(inner_w);
                            ui.set_min_height(well_h);
                            ui.set_max_height(well_h);
                            let show_live = is_live || person.active_workcell.is_some();
                            let painted = show_live
                                && stream::paint_dual_channel_live_well(
                                    ui,
                                    view,
                                    person,
                                    hue,
                                    time,
                                    inner_w,
                                    well_h,
                                    well_h >= 240.0_f32,
                                    p,
                                    dark,
                                );
                            if !painted {
                                if show_live {
                                    stream::paint_contemplating_live_well(
                                        ui,
                                        person,
                                        last_response,
                                        hue,
                                        time,
                                        inner_w,
                                        well_h,
                                        p,
                                        dark,
                                    );
                                } else {
                                    paint_resting_prose_well(
                                        ui,
                                        view,
                                        person,
                                        hue,
                                        inner_w,
                                        well_h,
                                        ("stage-live-grid-resting", &person.id),
                                        p,
                                        dark,
                                    );
                                }
                            }
                        },
                    );
                });

            // 2.5px left identity spine
            let r = frame_resp.response.rect;
            let spine_r = Rect::from_min_max(
                pos2(r.left() + 2.0_f32, r.top() + 7.0_f32),
                pos2(r.left() + 4.5_f32, r.bottom() - 7.0_f32),
            );
            if spine_r.height() >= 8.0_f32 {
                let breath = if animating && is_live {
                    0.55_f32 + 0.45_f32 * design::organic_breath(time, 3.2_f64, edges::phase_for(&person.id))
                } else {
                    0.85_f32
                };
                ui.painter().rect_filled(
                    spine_r,
                    CornerRadius::same(2),
                    p.ink_on(hue, fill).gamma_multiply(breath),
                );
            }

            if ui.rect_contains_pointer(r) {
                *next_hovered = Some(Node::Persona(person.id.clone()));
            }
        },
    );

    if header_clicked && !expand_clicked {
        *focus = Focus::Persona(person.id.clone());
    }
    expand_clicked
}

#[allow(clippy::too_many_arguments)]
fn paint_pinned_live_stream_card(
    ui: &mut Ui,
    view: &View,
    stream: &StreamMonitorState,
    person: &PersonaNow,
    card_rect: Rect,
    time: f64,
    animating: bool,
    now_unix: i64,
    allow_tooltips: bool,
    focus: &mut Focus,
    next_hovered: &mut Option<Node>,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let hue = view.color(&person.id);
    let is_live = person.state.is_live();
    let trace = stream.trace(&person.id);
    let live_bps = trace
        .map(|t| t.bytes_per_sec)
        .filter(|b| b.is_finite() && *b > 0.0_f32)
        .unwrap_or(0.0_f32);
    let (status_lbl, status_tone) = live_stage_status_spec(person, hue, p);
    let eff_work = view.scope_work.or(person.work.as_deref());
    let last_response = view
        .flow
        .persona_for_scope(&person.id, eff_work)
        .and_then(|fp| fp.last_response.as_deref());

    let fill = if is_live {
        p.panel
            .lerp_to_gamma(hue, if dark { 0.055_f32 } else { 0.028_f32 })
    } else {
        p.panel
    };
    let border_col = if is_live {
        p.ink_on(hue, fill).gamma_multiply(0.75_f32)
    } else {
        p.border_for(hue)
    };
    let margin = Margin {
        left: 13,
        right: 11,
        top: 9,
        bottom: 9,
    };
    let card_w = card_rect.width().max(160.0_f32);
    let card_h = card_rect.height().max(120.0_f32);
    let inner_w = (card_w - f32::from(margin.left + margin.right) - 3.0_f32).max(120.0_f32);
    let inner_h = (card_h - f32::from(margin.top + margin.bottom) - 3.0_f32).max(80.0_f32);

    let has_trail =
        stream::format_active_tool_only_chip(person, 44).is_some() || !person.recent_tools.is_empty();
    let hdr_h = 28.0_f32;
    let trail_h = if has_trail { 18.0_f32 } else { 0.0_f32 };
    let footer_h = 22.0_f32;
    let gap_y = 6.0_f32;
    let well_h = (inner_h
        - hdr_h
        - gap_y
        - if has_trail { trail_h + gap_y } else { 0.0_f32 }
        - footer_h
        - gap_y)
        .max(40.0_f32);

    let mut back_to_grid = false;

    ui.scope_builder(
        UiBuilder::new()
            .id_salt(("stage-live-pinned-card", &person.id))
            .max_rect(card_rect)
            .layout(egui::Layout::top_down(Align::Min)),
        |ui| {
            ui.set_clip_rect(ui.clip_rect().intersect(card_rect));
            let frame_resp = egui::Frame::new()
                .fill(fill)
                .stroke(Stroke::new(1.3_f32, border_col))
                .corner_radius(CornerRadius::same(11))
                .shadow(widgets::folio_shadow(dark))
                .inner_margin(margin)
                .show(ui, |ui| {
                    ui.set_width(inner_w);
                    ui.set_min_height(inner_h);
                    ui.set_max_height(inner_h);
                    ui.spacing_mut().item_spacing.y = gap_y;

                    // Header row
                    egui::Sides::new()
                        .height(hdr_h)
                        .spacing(8.0_f32)
                        .shrink_left()
                        .show(
                            ui,
                            |ui| {
                                ui.set_clip_rect(ui.clip_rect().intersect(ui.max_rect()));
                                let spacing_x = 6.0_f32;
                                ui.spacing_mut().item_spacing.x = spacing_x;
                                let (sr, _) =
                                    ui.allocate_exact_size(vec2(24.0_f32, 24.0_f32), Sense::hover());
                                view.paint_sigil(ui, sr, &person.id);

                                let epoch_w = compact_epoch_badge_width(ui, person.epoch);
                                let status_w = live_status_badge_width(ui, status_lbl);
                                let wc_badge = person.active_workcell.as_ref().map(|wc| {
                                    let wc_lbl = wc.badge_label();
                                    let wc_text = if wc_lbl.trim().is_empty() {
                                        "ACP Workcell".to_owned()
                                    } else {
                                        clip(&wc_lbl, 28)
                                    };
                                    let wfill = widgets::dual_wash(p, dark, TEAL);
                                    let wink = p.ink_on(TEAL, wfill);
                                    let wg = WidgetText::from(
                                        design::mono_bold(&wc_text, 9.4_f32).color(wink),
                                    )
                                    .into_galley(
                                        ui,
                                        Some(TextWrapMode::Extend),
                                        f32::INFINITY,
                                        TextStyle::Small,
                                    );
                                    let ww = (wg.size().x + 10.0_f32).ceil();
                                    (wc, wfill, wink, wg, ww)
                                });
                                let (name_max_w, show_epoch, show_status) =
                                    live_header_lhs_name_budget(
                                        ui.available_width(),
                                        spacing_x,
                                        epoch_w,
                                        status_w,
                                        wc_badge.as_ref().map(|(_, _, _, _, ww)| *ww),
                                    );

                                let name_galley = WidgetText::from(
                                    design::semibold(&person.label, 14.5_f32).color(p.text),
                                )
                                .into_galley(
                                    ui,
                                    Some(TextWrapMode::Truncate),
                                    name_max_w,
                                    TextStyle::Body,
                                );
                                ui.add(egui::Label::new(name_galley).selectable(false));

                                if show_epoch {
                                    paint_compact_epoch_badge(
                                        ui,
                                        person.epoch,
                                        hue,
                                        allow_tooltips,
                                        p,
                                        dark,
                                    );
                                }
                                if show_status {
                                    paint_live_status_badge(ui, status_lbl, status_tone, p, dark);
                                }

                                if let Some((wc, wfill, wink, wg, ww)) = wc_badge {
                                    if ui.available_width() >= ww {
                                        let (wr, wresp) = ui.allocate_exact_size(
                                            vec2(ww, 17.0_f32),
                                            Sense::hover(),
                                        );
                                        ui.painter().rect_filled(wr, CornerRadius::same(5), wfill);
                                        ui.painter().galley(
                                            pos2(
                                                wr.center().x - wg.size().x * 0.5_f32,
                                                wr.center().y - wg.size().y * 0.5_f32,
                                            ),
                                            wg,
                                            wink,
                                        );
                                        let _ = stage_hover_text_lazy(
                                            wresp,
                                            allow_tooltips,
                                            || stream::format_workcell_hover_tooltip(wc),
                                        );
                                    }
                                } else {
                                    let raw_model = person
                                        .active_call_model
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .or_else(|| {
                                            let m = person.model.trim();
                                            (!m.is_empty()).then_some(m)
                                        });
                                    if let Some(rm) = raw_model {
                                        let badge = design::short_model_badge(rm);
                                        if !badge.is_empty() {
                                            let mg = WidgetText::from(
                                                RichText::new(&badge)
                                                    .monospace()
                                                    .size(9.6_f32)
                                                    .color(p.muted),
                                            )
                                            .into_galley(
                                                ui,
                                                Some(TextWrapMode::Extend),
                                                f32::INFINITY,
                                                TextStyle::Small,
                                            );
                                            if ui.available_width() >= mg.size().x + 4.0_f32 {
                                                ui.add(egui::Label::new(mg).selectable(false));
                                            }
                                        }
                                    }
                                }
                            },
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                if paint_stage_pill_btn(
                                    ui,
                                    "⤡ Back to grid",
                                    true,
                                    hue,
                                    "Return to multi-persona live stream grid (Esc)",
                                    allow_tooltips,
                                    p,
                                    dark,
                                )
                                .clicked()
                                {
                                    back_to_grid = true;
                                }

                                if let Some(elapsed) =
                                    stream::format_elapsed_at(person.call_started_at, now_unix)
                                {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(elapsed)
                                                .monospace()
                                                .size(10.0_f32)
                                                .color(p.ink_on(hue, fill)),
                                        )
                                        .extend()
                                        .selectable(false),
                                    );
                                }
                                if let Some(tp) = stream::throughput_summary(person, trace) {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(tp)
                                                .monospace()
                                                .size(9.6_f32)
                                                .color(if live_bps >= 1.0_f32 {
                                                    p.ink_on(TEAL, fill)
                                                } else {
                                                    p.muted
                                                }),
                                        )
                                        .extend()
                                        .selectable(false),
                                    );
                                }
                                if is_live {
                                    stream::paint_micro_cadence_spark(
                                        ui, trace, person, hue, time, p, dark,
                                    );
                                }
                            },
                        );

                    if has_trail {
                        paint_live_card_tool_trail(
                            ui,
                            person,
                            inner_w,
                            trail_h,
                            allow_tooltips,
                            p,
                            dark,
                        );
                    }

                    // Full-height live prose well (25–35+ wrapped lines!)
                    ui.allocate_ui_with_layout(
                        vec2(inner_w, well_h),
                        egui::Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_width(inner_w);
                            ui.set_min_height(well_h);
                            ui.set_max_height(well_h);
                            let show_live = is_live || person.active_workcell.is_some();
                            let painted = show_live
                                && stream::paint_dual_channel_live_well(
                                    ui, view, person, hue, time, inner_w, well_h, true, p, dark,
                                );
                            if !painted {
                                if show_live {
                                    stream::paint_contemplating_live_well(
                                        ui,
                                        person,
                                        last_response,
                                        hue,
                                        time,
                                        inner_w,
                                        well_h,
                                        p,
                                        dark,
                                    );
                                } else {
                                    // Full-height readable scrollable inline Markdown view for pinned resting personas
                                    paint_resting_prose_well(
                                        ui,
                                        view,
                                        person,
                                        hue,
                                        inner_w,
                                        well_h,
                                        ("stage-live-pinned-resting", &person.id),
                                        p,
                                        dark,
                                    );
                                }
                            }
                        },
                    );

                    // Footer bar: turn count, top drives, next step, and Focus Drawer button
                    egui::Sides::new()
                        .height(footer_h)
                        .spacing(8.0_f32)
                        .shrink_left()
                        .show(
                            ui,
                            |ui| {
                                ui.set_clip_rect(ui.clip_rect().intersect(ui.max_rect()));
                                ui.spacing_mut().item_spacing.x = 8.0_f32;
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!("Turn {}", person.turn))
                                            .monospace()
                                            .size(9.8_f32)
                                            .color(p.muted),
                                    )
                                    .extend()
                                    .selectable(false),
                                );
                                if let Some(drive) = person.top_drives.first() {
                                    let dir = if drive.delta > 0.05_f32 {
                                        " ↑"
                                    } else if drive.delta < -0.05_f32 {
                                        " ↓"
                                    } else {
                                        ""
                                    };
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(format!("· {}{dir}", drive.label))
                                                .size(10.5_f32)
                                                .color(p.ink_on(hue, fill)),
                                        )
                                        .extend()
                                        .selectable(false),
                                    );
                                }
                                if let Some(next) = person
                                    .next_step
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    let clean = stream::sanitize_single_line_preview(
                                        &stream::strip_workspace_prefixes(next, view.root),
                                    );
                                    if !clean.is_empty() {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(format!("· Next: {clean}"))
                                                    .size(10.5_f32)
                                                    .color(p.muted),
                                            )
                                            .truncate()
                                            .selectable(false),
                                        );
                                    }
                                }
                            },
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0_f32;
                                if paint_stage_pill_btn(
                                    ui,
                                    "Inspect in Drawer ↗",
                                    false,
                                    hue,
                                    "Inspect full persona state, messages & controls in Focus Drawer",
                                    allow_tooltips,
                                    p,
                                    dark,
                                )
                                .clicked()
                                {
                                    *focus = Focus::Persona(person.id.clone());
                                }
                            },
                        );
                });

            let r = frame_resp.response.rect;
            let spine_r = Rect::from_min_max(
                pos2(r.left() + 2.0_f32, r.top() + 8.0_f32),
                pos2(r.left() + 4.8_f32, r.bottom() - 8.0_f32),
            );
            if spine_r.height() >= 8.0_f32 {
                let spine_alpha = if animating && is_live {
                    0.55_f32
                        + 0.45_f32
                            * design::organic_breath(time, 3.2_f64, edges::phase_for(&person.id))
                } else {
                    0.90_f32
                };
                ui.painter().rect_filled(
                    spine_r,
                    CornerRadius::same(2),
                    p.ink_on(hue, fill).gamma_multiply(spine_alpha),
                );
            }
            if ui.rect_contains_pointer(r) {
                *next_hovered = Some(Node::Persona(person.id.clone()));
            }
        },
    );

    back_to_grid
}

#[allow(clippy::too_many_arguments)]
fn paint_resting_stream_card(
    ui: &mut Ui,
    view: &View,
    person: &PersonaNow,
    card_w: f32,
    card_h: f32,
    allow_tooltips: bool,
    focus: &mut Focus,
    next_hovered: &mut Option<Node>,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let (slot_id, slot_rect) = ui.allocate_space(vec2(card_w, card_h));
    if !ui.is_rect_visible(slot_rect) {
        let _ = ui.interact(slot_rect, slot_id, Sense::hover());
        return false;
    }

    let hue = view.color(&person.id);
    let selected = matches!(focus, Focus::Persona(id) if id == &person.id);
    let (status_lbl, status_tone) = live_stage_status_spec(person, hue, p);
    let fill = if selected {
        p.panel
            .lerp_to_gamma(hue, if dark { 0.12_f32 } else { 0.07_f32 })
    } else if dark {
        p.panel.lerp_to_gamma(p.plinth, 0.25_f32)
    } else {
        p.panel
    };
    let stroke = if selected {
        Stroke::new(1.3_f32, p.ink_on(hue, fill))
    } else {
        Stroke::new(0.85_f32, p.hairline.lerp_to_gamma(p.border, 0.45_f32))
    };
    let margin = Margin {
        left: 10,
        right: 8,
        top: 6,
        bottom: 6,
    };
    let inner_w = (card_w - f32::from(margin.left + margin.right) - 2.0_f32).max(120.0_f32);
    let inner_h = (card_h - f32::from(margin.top + margin.bottom) - 2.0_f32).max(40.0_f32);
    let (_, preview_text) = persona_resting_prose(view, person, false);
    let max_preview_rows: usize = if card_h >= 104.0_f32 { 4 } else { 3 };

    let mut expand_clicked = false;
    let mut card_clicked = false;

    ui.scope_builder(
        UiBuilder::new()
            .id_salt(("stage-live-resting-card", &person.id))
            .max_rect(slot_rect)
            .layout(egui::Layout::top_down(Align::Min)),
        |ui| {
            ui.set_clip_rect(ui.clip_rect().intersect(slot_rect));
            let frame_resp = egui::Frame::new()
                .fill(fill)
                .stroke(stroke)
                .corner_radius(CornerRadius::same(9))
                .inner_margin(margin)
                .show(ui, |ui| {
                    ui.set_width(inner_w);
                    ui.set_min_height(inner_h);
                    ui.set_max_height(inner_h);
                    ui.spacing_mut().item_spacing.y = 4.0_f32;

                    egui::Sides::new()
                        .height(20.0_f32)
                        .spacing(4.0_f32)
                        .shrink_left()
                        .show(
                            ui,
                            |ui| {
                                ui.set_clip_rect(ui.clip_rect().intersect(ui.max_rect()));
                                let spacing_x = 5.0_f32;
                                ui.spacing_mut().item_spacing.x = spacing_x;
                                let (sr, _) =
                                    ui.allocate_exact_size(vec2(18.0_f32, 18.0_f32), Sense::hover());
                                view.paint_sigil(ui, sr, &person.id);

                                let epoch_w = compact_epoch_badge_width(ui, person.epoch);
                                let status_w = live_status_badge_width(ui, status_lbl);
                                let (name_max_w, show_epoch, show_status) =
                                    live_header_lhs_name_budget(
                                        ui.available_width(),
                                        spacing_x,
                                        epoch_w,
                                        status_w,
                                        None,
                                    );

                                let name_galley = WidgetText::from(
                                    design::semibold(&person.label, 11.8_f32).color(p.text),
                                )
                                .into_galley(
                                    ui,
                                    Some(TextWrapMode::Truncate),
                                    name_max_w,
                                    TextStyle::Body,
                                );
                                ui.add(egui::Label::new(name_galley).selectable(false));

                                if show_epoch {
                                    paint_compact_epoch_badge(
                                        ui,
                                        person.epoch,
                                        hue,
                                        allow_tooltips,
                                        p,
                                        dark,
                                    );
                                }
                                if show_status {
                                    paint_live_status_badge(ui, status_lbl, status_tone, p, dark);
                                }
                            },
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 4.0_f32;
                                if paint_stage_pill_btn(
                                    ui,
                                    "⤢",
                                    false,
                                    hue,
                                    "Expand full-height persona view",
                                    allow_tooltips,
                                    p,
                                    dark,
                                )
                                .clicked()
                                {
                                    expand_clicked = true;
                                }
                                if let Some(ts) = person.last_created.filter(|&t| t > 0) {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(clock(ts))
                                                .monospace()
                                                .size(9.2_f32)
                                                .color(p.muted),
                                        )
                                        .extend()
                                        .selectable(false),
                                    );
                                }
                            },
                        );

                    let body_h = (inner_h - 24.0_f32).max(16.0_f32);
                    let body_col = p.text.lerp_to_gamma(p.muted, 0.25_f32);
                    let mut job = egui::text::LayoutJob::simple(
                        preview_text,
                        FontId::proportional(11.1_f32),
                        body_col,
                        inner_w,
                    );
                    job.wrap.max_rows = max_preview_rows;
                    job.wrap.overflow_character = Some('…');
                    let galley = ui.painter().layout_job(job);
                    let (tr, tresp) =
                        ui.allocate_exact_size(vec2(inner_w, body_h), Sense::click());
                    ui.painter()
                        .with_clip_rect(ui.clip_rect().intersect(tr))
                        .galley(tr.min, galley, body_col);
                    let tresp = tresp.on_hover_cursor(CursorIcon::PointingHand);
                    if tresp.clicked() {
                        card_clicked = true;
                    }
                    if tresp.double_clicked() {
                        expand_clicked = true;
                    }
                });

            let r = frame_resp.response.rect;
            let spine_r = Rect::from_min_max(
                pos2(r.left() + 1.5_f32, r.top() + 6.0_f32),
                pos2(r.left() + 3.5_f32, r.bottom() - 6.0_f32),
            );
            if spine_r.height() >= 6.0_f32 {
                ui.painter().rect_filled(
                    spine_r,
                    CornerRadius::same(1),
                    p.ink_on(hue, fill).gamma_multiply(0.55_f32),
                );
            }
            if ui.rect_contains_pointer(r) {
                *next_hovered = Some(Node::Persona(person.id.clone()));
            }
        },
    );

    if card_clicked && !expand_clicked {
        *focus = Focus::Persona(person.id.clone());
    }
    expand_clicked
}

#[allow(clippy::too_many_arguments)]
fn paint_work_deliverables_pane<'a>(
    ui: &mut Ui,
    view: &View<'a>,
    state: &mut State,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    delta_view: &mut StageDeltaView,
    scoped_persona_count: usize,
    scoped_works: &[&'a WorkNode],
    pane_rect: Rect,
    active_lit: &LitSet,
    has_focus: bool,
    time: f64,
    animating: bool,
    allow_tooltips: bool,
    focus: &mut Focus,
    actions: &mut Actions,
    next_hovered: &mut Option<Node>,
    p: theme::Palette,
    dark: bool,
) {
    if !pane_rect.is_positive() || pane_rect.width() <= COL_INSET_X * 2.0_f32 {
        return;
    }

    let work_hdr_h = 22.0_f32;
    let work_hdr_rect = Rect::from_min_max(
        pos2(pane_rect.left() + COL_INSET_X, pane_rect.top()),
        pos2(
            (pane_rect.right() - COL_INSET_X).max(pane_rect.left() + 80.0_f32),
            (pane_rect.top() + work_hdr_h).min(pane_rect.bottom()),
        ),
    );

    let total_outcomes: usize = scoped_works.iter().map(|w| w.outcomes.len()).sum();
    let done_outcomes: usize = scoped_works.iter().map(|w| w.outcomes_complete).sum();
    let social_count = scoped_works.iter().filter(|w| w.is_social()).count();
    let work_title_base = if !scoped_works.is_empty() && social_count == scoped_works.len() {
        format!("EVENING TEA · {}", scoped_works.len())
    } else if social_count > 0 && social_count < scoped_works.len() {
        format!("WORK & TEA · {}", scoped_works.len())
    } else if !scoped_works.is_empty() {
        format!("WORK · {}", scoped_works.len())
    } else {
        "WORK".to_owned()
    };
    let chevron = if state.live_work_collapsed { "▸" } else { "▾" };
    let work_hdr_label = if total_outcomes > 0 {
        format!("{chevron} {work_title_base} · {done_outcomes}/{total_outcomes} outcomes")
    } else {
        format!("{chevron} {work_title_base}")
    };

    let mut toggle_work_collapse = false;
    ui.scope_builder(
        UiBuilder::new()
            .id_salt("stage-live-work-hdr")
            .max_rect(work_hdr_rect)
            .layout(egui::Layout::left_to_right(Align::Center)),
        |ui| {
            egui::Sides::new()
                .height(work_hdr_h)
                .spacing(6.0_f32)
                .shrink_left()
                .show(
                    ui,
                    |ui| {
                        ui.set_clip_rect(ui.clip_rect().intersect(ui.max_rect()));
                        let resp = ui
                            .add(
                                egui::Label::new(
                                    RichText::new(&work_hdr_label)
                                        .font(FontId::monospace(10.0_f32))
                                        .extra_letter_spacing(0.8_f32)
                                        .color(p.muted),
                                )
                                .truncate()
                                .selectable(false),
                            )
                            .interact(Sense::click())
                            .on_hover_cursor(CursorIcon::PointingHand);
                        let resp = stage_hover_text(
                            resp,
                            allow_tooltips,
                            if state.live_work_collapsed {
                                "Expand active Work & Outcomes"
                            } else {
                                "Collapse Work section to give Deliverables more space"
                            },
                        );
                        if resp.clicked() {
                            toggle_work_collapse = true;
                        }
                    },
                    |ui| {
                        if work_hdr_rect.width() >= 250.0_f32
                            && paint_stage_pill_btn(
                                ui,
                                "+ Brief",
                                false,
                                p.accent,
                                "Start a new brief for the ensemble",
                                allow_tooltips,
                                p,
                                dark,
                            )
                            .clicked()
                        {
                            actions.push(Action::NewBrief);
                        }
                    },
                );
        },
    );
    if toggle_work_collapse {
        state.live_work_collapsed = !state.live_work_collapsed;
    }

    let mut cursor_y = (work_hdr_rect.bottom() + 4.0_f32).min(pane_rect.bottom());
    if !state.live_work_collapsed {
        let avail_below = (pane_rect.bottom() - cursor_y).max(0.0_f32);
        let work_h = if scoped_works.is_empty() {
            168.0_f32.min(avail_below * 0.48_f32)
        } else {
            (pane_rect.height() * 0.34_f32)
                .clamp(128.0_f32, 260.0_f32)
                .min(avail_below * 0.48_f32)
        };
        if work_h >= 48.0_f32 {
            let work_rect = Rect::from_min_max(
                pos2(pane_rect.left(), cursor_y),
                pos2(pane_rect.right(), (cursor_y + work_h).min(pane_rect.bottom())),
            );
            let mut work_rects: BTreeMap<&'a str, Rect> = BTreeMap::new();
            let mut outcome_anchors: BTreeMap<&'a str, Pos2> = BTreeMap::new();
            ui.scope_builder(
                UiBuilder::new()
                    .id_salt("stage-live-works")
                    .max_rect(work_rect)
                    .layout(egui::Layout::top_down(Align::Min)),
                |ui| {
                    ui.set_clip_rect(ui.clip_rect().intersect(work_rect));
                    work_card::paint_works_column(
                        ui,
                        view,
                        scoped_works,
                        work_rect,
                        active_lit,
                        has_focus,
                        state.hovered.as_ref(),
                        time,
                        focus,
                        actions,
                        next_hovered,
                        &mut work_rects,
                        &mut outcome_anchors,
                        p,
                        dark,
                    );
                },
            );
            cursor_y = work_rect.bottom() + 6.0_f32;
        }
    }

    // Horizontal hairline separator between Work and Deliverables
    if cursor_y + 28.0_f32 < pane_rect.bottom() {
        ui.painter().hline(
            (pane_rect.left() + COL_INSET_X)..=(pane_rect.right() - COL_INSET_X),
            cursor_y,
            Stroke::new(
                0.75_f32,
                p.hairline
                    .gamma_multiply(if dark { 0.48_f32 } else { 0.62_f32 }),
            ),
        );
        cursor_y += 6.0_f32;
    }

    cursor_y = cursor_y.min(pane_rect.bottom());
    if cursor_y + 12.0_f32 >= pane_rect.bottom() {
        return;
    }

    // Bottom: Full DELIVERABLES / ROOM EXCHANGES column (~66% height, or ~90% when Work collapsed)
    let deliv_hdr_h = 20.0_f32;
    let deliv_hdr_rect = Rect::from_min_max(
        pos2(pane_rect.left() + COL_INSET_X, cursor_y),
        pos2(
            (pane_rect.right() - COL_INSET_X).max(pane_rect.left() + 80.0_f32),
            (cursor_y + deliv_hdr_h).min(pane_rect.bottom()),
        ),
    );
    let social_mode = social_room_mode_works(view);
    let deliv_title = if let Some(ref sw) = social_mode {
        let cnt = sw
            .iter()
            .map(|w| w.social_exchange_count)
            .sum::<usize>()
            .max(collect_social_room_exchanges(view.model, sw, 24).len());
        if cnt > 0 {
            format!("ROOM EXCHANGES · {cnt}")
        } else {
            "ROOM EXCHANGES".to_owned()
        }
    } else {
        let cnt = match view.scope_work {
            Some(wid) => view
                .model
                .deliveries
                .iter()
                .filter(|d| d.work == wid)
                .count(),
            None => view.model.deliveries.len(),
        };
        if cnt > 0 {
            format!("DELIVERABLES · {cnt}")
        } else {
            "DELIVERABLES".to_owned()
        }
    };
    {
        let painter = ui
            .painter()
            .with_clip_rect(ui.clip_rect().intersect(deliv_hdr_rect));
        paint_tracked_col_header(
            ui,
            &painter,
            deliv_hdr_rect.left(),
            deliv_hdr_rect.right(),
            deliv_hdr_rect.center().y,
            &[deliv_title.as_str(), "DELIVERABLES", "OUTPUTS"],
            p,
        );
    }

    let deliv_top = (deliv_hdr_rect.bottom() + 4.0_f32).min(pane_rect.bottom());
    let deliv_rect = Rect::from_min_max(pos2(pane_rect.left(), deliv_top), pane_rect.max);
    if deliv_rect.height() >= 32.0_f32 {
        let mut delivery_rects: Vec<(&'a str, &'a str, &'a str, Rect)> = Vec::new();
        let mut social_exchange_rects: Vec<(&'a str, &'a str, i64, Rect)> = Vec::new();
        ui.scope_builder(
            UiBuilder::new()
                .id_salt("stage-live-deliveries")
                .max_rect(deliv_rect)
                .layout(egui::Layout::top_down(Align::Min)),
            |ui| {
                ui.set_clip_rect(ui.clip_rect().intersect(deliv_rect));
                delivery_card::paint_deliveries_column(
                    ui,
                    view,
                    ledger,
                    delta_service,
                    delta_view,
                    scoped_persona_count,
                    deliv_rect,
                    state,
                    active_lit,
                    has_focus,
                    time,
                    animating,
                    focus,
                    actions,
                    next_hovered,
                    &mut delivery_rects,
                    &mut social_exchange_rects,
                    p,
                    dark,
                );
            },
        );
    }
}
