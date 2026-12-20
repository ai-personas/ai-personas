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
    model::{clip, Entry, Node, NowState, PersonaNow, StageModel, WorkNode},
    stream::StreamMonitorState,
    Action, Actions, Focus, View,
};
use crate::desktop::{
    delta::{service::DeltaService, ui::DeltaInspectorState, FileRevisionLedger},
    design, theme,
};
use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Margin, Pos2, Rect,
    RichText, Sense, Shape, Stroke, StrokeKind, TextStyle, TextWrapMode, Ui, UiBuilder, Vec2,
    WidgetText,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    sync::Arc,
};

const CORAL_ISSUE: Color32 = Color32::from_rgb(237, 133, 130);
const HEADER_H: f32 = 28.0_f32;
const HEADER_GAP: f32 = 8.0_f32;
const COL_INSET_X: f32 = 4.0_f32;
const MIN_COL1_W: f32 = 212.0_f32;
const MIN_COL2_W: f32 = 168.0_f32;
const MIN_COL3_W: f32 = 198.0_f32;
const MIN_GAP1_W: f32 = 26.0_f32;
const MIN_GAP2_W: f32 = 24.0_f32;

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
        let col1_w = MIN_COL1_W + extra * 0.39_f32;
        let col2_w = MIN_COL2_W + extra * 0.27_f32;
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
fn stage_hover_text(
    resp: egui::Response,
    allow_tooltips: bool,
    tip: impl Into<WidgetText>,
) -> egui::Response {
    if allow_tooltips {
        resp.on_hover_text(tip)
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
            .then_with(|| a.label.to_ascii_lowercase().cmp(&b.label.to_ascii_lowercase()))
            .then_with(|| a.id.cmp(&b.id))
    });

    // Only animate when at least one persona is live or settling (strict 0.0 Hz when idle).
    // Single animation repaint coordinator lives in `stage.rs` — zero redundant repaint here.
    let ui_now = ui.ctx().input(|i| i.time);
    let any_live = scoped_personas.iter().any(|person| person.state.is_live());
    let animating = any_live || stream.is_animating(model, ui_now);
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

    let has_focus = *focus != Focus::None;
    let active_lit = resolve_active_lit_cached(state, view, focus);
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

    if stage_rect.width() < min_stage_w {
        // Guarantee mathematically zero card overlap on narrow windows via smooth horizontal pan
        let scroll_out = egui::ScrollArea::horizontal()
            .id_salt("stage-canvas-hscroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let h = (stage_rect.height() - 10.0_f32).max(180.0_f32);
                let (virtual_rect, _) = ui.allocate_exact_size(vec2(min_stage_w, h), Sense::hover());
                render_stage(ui, virtual_rect);
            });
        let can_scroll_left = scroll_out.state.offset.x > 2.0_f32;
        let can_scroll_right = scroll_out.content_size.x > scroll_out.inner_rect.width() + 2.0_f32
            && scroll_out.state.offset.x + scroll_out.inner_rect.width()
                < scroll_out.content_size.x - 2.0_f32;
        if can_scroll_left {
            paint_stage_hscroll_cue(ui.painter(), scroll_out.inner_rect, true, p);
        }
        if can_scroll_right {
            paint_stage_hscroll_cue(ui.painter(), scroll_out.inner_rect, false, p);
        }
    } else {
        render_stage(ui, stage_rect);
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
    if !(y3 - y0 >= 36.0_f32) {
        return;
    }
    let fade = 32.0_f32.min((y3 - y0) * 0.25_f32);
    let y1 = y0 + fade;
    let y2 = y3 - fade;
    let mid_col = p
        .hairline
        .gamma_multiply(if dark { 0.44_f32 } else { 0.60_f32 });
    let half_w = 0.45_f32;

    let mut mesh = egui::Mesh::default();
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
    painter.add(Shape::mesh(mesh));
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
    if !center.x.is_finite()
        || !center.y.is_finite()
        || !rx.is_finite()
        || !ry.is_finite()
        || !(rx > 2.0_f32 && ry > 2.0_f32)
        || center_col.a() == 0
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
    let mut mesh = egui::Mesh::default();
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
            &mut mesh,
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
            &mut mesh,
            w_rect.center(),
            (w_rect.width() * 0.80_f32).max(120.0_f32),
            (w_rect.height().max(110.0_f32) * 0.85_f32).max(100.0_f32),
            hearth_hue.gamma_multiply(peak),
            24,
        );
    }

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
            let mut mesh = egui::Mesh::default();
            mesh.colored_vertex(hdr_fade_rect.left_top(), l_col);
            mesh.colored_vertex(hdr_fade_rect.right_top(), r_col);
            mesh.colored_vertex(hdr_fade_rect.right_bottom(), r_col);
            mesh.colored_vertex(hdr_fade_rect.left_bottom(), l_col);
            mesh.add_triangle(0, 1, 2);
            mesh.add_triangle(0, 2, 3);
            painter.add(Shape::mesh(mesh));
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
        let mut mesh = egui::Mesh::default();
        let solid = p.canvas.gamma_multiply(0.92_f32);
        let (l_col, r_col) = if is_left {
            (solid, Color32::TRANSPARENT)
        } else {
            (Color32::TRANSPARENT, solid)
        };
        mesh.colored_vertex(fade_rect.left_top(), l_col);
        mesh.colored_vertex(fade_rect.right_top(), r_col);
        mesh.colored_vertex(fade_rect.right_bottom(), r_col);
        mesh.colored_vertex(fade_rect.left_bottom(), l_col);
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
        painter.add(Shape::mesh(mesh));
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
    let card_w = stage_rect.width().min(440.0_f32).max(240.0_f32);
    let height_id = ui.id().with(("stage-empty-workspace-h", card_w as i32));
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
    out.sort_by(|a, b| b.seq.cmp(&a.seq));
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

    // Compact "+ Persona" action pill right-aligned inside column 1's header.
    let add_lbl = if layout.col1.width() < 236.0_f32 { "+" } else { "+ Persona" };
    let (add_galley, add_pill_w) = shape_header_pill(ui, add_lbl);
    let col1_right_limit = if layout.col1.width() >= add_pill_w + 88.0_f32 {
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
