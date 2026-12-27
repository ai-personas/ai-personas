//! Right Focus drawer: everyday collaboration without leaving the Stage.
//! Inspects whatever is focused — holistic workspace pulse, live persona mind
//! & direct message channel, work & outcomes hub, outcome detail, delivery
//! review & direct artifact launcher, full event reader, or inline human
//! request responder — while deep tools stay one quiet click away.
mod composer;
mod delivery;
mod overview;
mod persona;
mod quick_peek;
mod work;

use quick_peek::QuickPeekEntry;
use super::{
    canvas::StageDeltaView,
    chip, clock,
    model::{
        clip, outcome_is_withdrawn, DeliveryArtifact, DeliveryNode, Entry, EntryKind, Node,
        NowState, OutcomeNode, PersonaNow, StageModel, WorkNode, WorkcellSummary,
    },
    stream::{self, StreamMonitorState},
    Action, Actions, Focus, Tool, View,
};
use super::super::widgets::{dual_border, dual_wash, palette_is_dark};
use crate::desktop::{
    delta::{
        service::DeltaService,
        ui::DeltaInspectorState,
        DeltaResult, FileRevision, FileRevisionLedger, RevisionSource,
    },
    design, document,
    fmt::{self, contains_ascii_ci, format_bytes, short_path_leaf},
    theme,
};
use eframe::egui::{self, pos2, vec2, Color32, FontId, RichText, Sense, Stroke, Ui};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

const CORAL: Color32 = Color32::from_rgb(237, 133, 130);
const TEAL: Color32 = Color32::from_rgb(103, 198, 185);

struct TimelineCache {
    timeline_generation: u64,
    timeline_len: usize,
    focus: Focus,
    limit: usize,
    indices: Vec<usize>,
}

struct DeliverySearchCache {
    records_generation: u64,
    work_id: String,
    query: String,
    matches: Vec<String>,
}

struct OverviewDeltaGroup {
    latest_rev_id: u64,
    paired_rev_id: Option<u64>,
    edit_count: usize,
    rev_range: String,
}

struct OverviewDeltasCache {
    ledger_gen: u64,
    revisions_len: usize,
    scope_work: Option<String>,
    groups: Vec<OverviewDeltaGroup>,
    total_changes: usize,
    has_mixed_sources: bool,
}

struct OverviewScopeCache {
    records_gen: u64,
    timeline_gen: u64,
    persona_states: Vec<(NowState, bool, bool)>,
    scope_work: Option<String>,
    open_work_indices: Vec<usize>,
    dissolved_work_indices: Vec<usize>,
    agreement_work_indices: Vec<usize>,
    primary_open_work_idx: Option<usize>,
    scoped_delivery_indices: Vec<usize>,
    scoped_persona_indices: Vec<usize>,
    active_persona_indices: Vec<usize>,
    non_active_persona_indices: Vec<usize>,
    scoped_outcomes_count: usize,
    scoped_live: usize,
    scoped_uncertain: usize,
    scoped_paused: usize,
    scoped_waiting: usize,
    scoped_stopped: usize,
    scoped_idle: usize,
    scoped_retired: usize,
    scoped_rejections: usize,
    scoped_requests: usize,
    scoped_awaiting_review: usize,
    scoped_social_only: bool,
    scoped_social_exchanges: usize,
    peer_dialogue_seqs: Vec<i64>,
    now_meta: String,
}

struct OutcomeLinkedDeliveriesCache {
    records_gen: u64,
    timeline_gen: u64,
    ledger_gen: u64,
    outcome_ref: String,
    delivery_refs: Vec<String>,
}

struct DirectionalPeerRow {
    id: String,
    sent: u32,
    recv: u32,
    fallback_total: u32,
    snippet: Option<String>,
}

struct MindPeersCache {
    records_gen: u64,
    timeline_gen: u64,
    flow_gen: u64,
    persona_id: String,
    scope_work: Option<String>,
    peers: Vec<DirectionalPeerRow>,
    total_relays: usize,
    sent_relays: usize,
    recv_relays: usize,
    self_relays: usize,
    summary_text: String,
    full_hdr: String,
    compact_hdr: String,
}

struct PersonaActivityCache {
    timeline_gen: u64,
    timeline_len: usize,
    flow_gen: u64,
    persona_id: String,
    scope_work: Option<String>,
    pass_filter: DrawerPassFilter,
    show_all_passes: bool,
    indices: Vec<usize>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum DrawerOutputStreamTab {
    #[default]
    All,
    Stdout,
    Stderr,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum DrawerPassFilter {
    #[default]
    All,
    Sent,
    Recv,
    SelfLoop,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PersonaChapter {
    #[default]
    VoiceNow,
    WorkDeltas,
    MindPeers,
}

impl PersonaChapter {
    const ALL: [Self; 3] = [Self::VoiceNow, Self::WorkDeltas, Self::MindPeers];

    fn label(self) -> &'static str {
        match self {
            Self::VoiceNow => "Voice & Now",
            Self::WorkDeltas => "Work & Deltas",
            Self::MindPeers => "Mind & Peers",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum RequestDisposition {
    #[default]
    Observation,
    Complete,
    Unable,
}

impl RequestDisposition {
    const ALL: [Self; 3] = [Self::Observation, Self::Complete, Self::Unable];

    fn label(self) -> &'static str {
        match self {
            Self::Observation => "Observation",
            Self::Complete => "Complete",
            Self::Unable => "Unable",
        }
    }

    fn cta_label(self) -> &'static str {
        match self {
            Self::Observation => "Send observation",
            Self::Complete => "Report complete",
            Self::Unable => "Report unable",
        }
    }

    fn response(self) -> ai_personas::neural::human_requests::Response {
        match self {
            Self::Observation => ai_personas::neural::human_requests::Response::Contribute,
            Self::Complete => ai_personas::neural::human_requests::Response::Complete,
            Self::Unable => ai_personas::neural::human_requests::Response::Unable,
        }
    }

    fn hint(self) -> &'static str {
        match self {
            Self::Observation => "Share an observation without closing the request…",
            Self::Complete => "Summarize completion for the requester…",
            Self::Unable => "Explain why this step cannot be completed…",
        }
    }
}

#[derive(Default)]
pub(crate) struct State {
    msg_drafts: BTreeMap<(String, String), String>,
    msg_target: String,
    msg_work: String,
    return_open: bool,
    return_note: String,
    return_delivery: String,
    request_reply: String,
    request_ref: String,
    request_disposition: RequestDisposition,
    delivery_search: String,
    delivery_search_work: String,
    show_all_outcomes_work: String,
    show_all_deliveries_work: String,
    show_all_outcomes_persona: String,
    show_all_deliveries_persona: String,
    peek_ref: Option<String>,
    peek_cache: BTreeMap<String, QuickPeekEntry>,
    peek_lru_clock: u64,
    timeline_cache: Option<TimelineCache>,
    delivery_search_cache: Option<DeliverySearchCache>,
    overview_deltas_cache: Option<OverviewDeltasCache>,
    overview_scope_cache: Option<Arc<OverviewScopeCache>>,
    outcome_linked_deliveries_cache: Option<OutcomeLinkedDeliveriesCache>,
    mind_peers_cache: Option<Arc<MindPeersCache>>,
    persona_activity_cache: Option<PersonaActivityCache>,
    pub(crate) delta_inspector: DeltaInspectorState,
    last_delta_scroll_rev: Option<u64>,
    last_narrow_delta_rev: Option<u64>,
    narrow_diff_no_wrap: bool,
    cmd_index_by_persona: BTreeMap<String, usize>,
    cmd_stream_tab: DrawerOutputStreamTab,
    cmd_expanded: bool,
    response_expanded_persona: Option<String>,
    pause_details_expanded_persona: Option<String>,
    pass_filter: DrawerPassFilter,
    show_all_passes_persona: Option<String>,
    persona_chapter: PersonaChapter,
    work_brief_open_id: Option<String>,
    last_focus: Option<Focus>,
    overview_scroll_key: Option<(PathBuf, Option<String>)>,
    reset_overview_scroll: bool,
}

impl State {
    fn cached_timeline(
        &mut self,
        timeline_generation: u64,
        timeline_len: usize,
        key_focus: &Focus,
        limit: usize,
        compute: impl FnOnce() -> Vec<usize>,
    ) -> &[usize] {
        let hit = self.timeline_cache.as_ref().is_some_and(|c| {
            c.timeline_generation == timeline_generation
                && c.timeline_len == timeline_len
                && c.focus == *key_focus
                && c.limit == limit
        });
        if !hit {
            self.timeline_cache = Some(TimelineCache {
                timeline_generation,
                timeline_len,
                focus: key_focus.clone(),
                limit,
                indices: compute(),
            });
        }
        self.timeline_cache
            .as_ref()
            .map_or(&[], |c| c.indices.as_slice())
    }

    fn cached_delivery_search(&mut self, model: &StageModel, w: &WorkNode) -> &[String] {
        let trimmed = self.delivery_search.trim();
        let hit = self.delivery_search_cache.as_ref().is_some_and(|c| {
            c.records_generation == model.records_generation
                && c.work_id == w.id
                && c.query == trimmed
        });
        if !hit {
            let is_ascii = trimmed.is_ascii();
            let unicode_lower = if is_ascii {
                None
            } else {
                Some(trimmed.to_lowercase())
            };
            let matches_text = |haystack: &str| -> bool {
                if is_ascii {
                    contains_ascii_ci(haystack, trimmed)
                } else if let Some(ref uq) = unicode_lower {
                    haystack.to_lowercase().contains(uq.as_str())
                } else {
                    true
                }
            };
            let matches: Vec<String> = w
                .deliveries
                .iter()
                .filter(|r| {
                    model.delivery(r).is_some_and(|d| {
                        matches_text(&d.title)
                            || matches_text(&d.scope)
                            || matches_text(model.label(&d.owner))
                            || d.artifacts
                                .iter()
                                .any(|a| matches_text(&a.name) || matches_text(&a.path))
                    })
                })
                .cloned()
                .collect();
            self.delivery_search_cache = Some(DeliverySearchCache {
                records_generation: model.records_generation,
                work_id: w.id.clone(),
                query: trimmed.to_owned(),
                matches,
            });
        }
        self.delivery_search_cache
            .as_ref()
            .map_or(&[], |c| c.matches.as_slice())
    }
}

/// Paint the drawer contents (the caller owns the side panel).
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
    if state.last_focus.as_ref() != Some(&*focus) {
        if state.last_focus.is_some() {
            delta_service.bump_viewport_epoch();
        }
        if *focus == Focus::None {
            state.reset_overview_scroll = true;
        }
        state.last_focus = Some(focus.clone());
    }
    let drawer_w = ui
        .available_width()
        .min(ui.clip_rect().width())
        .max(80.0_f32);
    ui.set_max_width(drawer_w);
    match focus.clone() {
        Focus::None => overview::overview(
            ui,
            view,
            state,
            stream,
            ledger,
            delta_service,
            delta_view,
            focus,
            actions,
        ),
        Focus::Persona(id) => persona::persona(
            ui,
            view,
            state,
            stream,
            ledger,
            delta_service,
            delta_view,
            &id,
            focus,
            actions,
        ),
        Focus::Work(id) => {
            work::work(ui, view, state, &id, focus, actions);
        }
        Focus::Outcome(r) => {
            work::outcome(ui, view, state, ledger, &r, focus, actions);
        }
        Focus::Delivery(r) => delivery::delivery(
            ui,
            view,
            state,
            ledger,
            delta_service,
            delta_view,
            &r,
            focus,
            actions,
        ),
        Focus::Event(seq) => event(ui, view, state, seq, focus, actions),
        Focus::Request(r) => {
            request(ui, view, state, &r, focus, actions);
        }
    }
    if state.last_focus.as_ref() != Some(&*focus) {
        delta_service.bump_viewport_epoch();
        if *focus == Focus::None {
            state.reset_overview_scroll = true;
        }
        state.last_focus = Some(focus.clone());
    }
}

/// Cap layout-convergence `request_repaint()` retries to at most 2 consecutive
/// frames under a single stable `egui::Id` (never per-entity dynamic IDs) so
/// fractional rounding or clipping can never spin into an infinite repaint loop.
/// Returns `true` when a convergence repaint was granted on this frame.
pub(super) fn request_bounded_convergence_repaint(ctx: &egui::Context, id: egui::Id) -> bool {
    let frame = ctx.cumulative_frame_nr();
    let now_t = ctx.input(|i| i.time);
    let (prev_frame, prev_t, prev_streak) = ctx
        .data(|d| d.get_temp::<(u64, f64, u8)>(id))
        .unwrap_or((0, -1.0, 0));
    let within_burst = (now_t - prev_t).abs() <= 0.25;
    let streak = if prev_streak > 0 && within_burst && frame <= prev_frame.saturating_add(1) {
        prev_streak.saturating_add(1)
    } else {
        1
    };
    ctx.data_mut(|d| d.insert_temp(id, (frame, now_t, streak)));
    if streak <= 2 {
        ctx.request_repaint();
        true
    } else {
        false
    }
}

/// Request a bounded convergence repaint when a bottom-pinned `TopBottomPanel`
/// has not yet settled flush against `avail_before.bottom()`.
pub(super) fn request_bottom_panel_convergence(
    ctx: &egui::Context,
    id: egui::Id,
    panel_rect: egui::Rect,
    avail_before: egui::Rect,
) {
    if panel_rect.height() <= avail_before.height() + 0.5_f32
        && (panel_rect.bottom() - avail_before.bottom()).abs() > 1.0_f32
    {
        let _ = request_bounded_convergence_repaint(ctx, id);
    }
}

/// Strictly bounded vertical scroll body occupying the remaining height below a
/// drawer's pinned header/tab bar without ever pushing the side panel wider.
pub(super) fn drawer_scroll_body(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash,
    top_margin: i8,
    bottom_margin: i8,
    add_contents: impl FnOnce(&mut Ui),
) {
    drawer_scroll_body_resettable(ui, id_salt, top_margin, bottom_margin, false, add_contents);
}

/// 4-stop alpha gradient fade `Mesh` ramping to **100% opaque `panel_bg`** (`alpha = 255`)
/// strictly inside the scroll viewport so zero text descenders can bleed through or get
/// hard-sliced against the `More` or `Back to top` strips.
fn paint_vertical_scroll_fade_mesh(
    painter: &egui::Painter,
    rect: egui::Rect,
    panel_bg: Color32,
    fade_to_bottom: bool,
) {
    if !rect.is_finite() || !rect.is_positive() {
        return;
    }
    let h = rect.height();
    let w = rect.width();
    if h <= 0.5_f32 || w <= 0.5_f32 {
        return;
    }
    let (r, g, b) = (panel_bg.r(), panel_bg.g(), panel_bg.b());
    // Nonlinear 4-stop ease-in curve: gentle feathered top, rapid dissolve, 100% solid seal.
    const STOPS: [(f32, u8); 4] = [
        (0.00_f32, 0),
        (0.38_f32, 64),
        (0.74_f32, 204),
        (1.00_f32, 255),
    ];
    design::paint_pooled_mesh(painter, 8, 6, |mesh| {
        mesh.reserve_vertices(8);
        mesh.reserve_triangles(6);
        for (idx, &(t, alpha)) in STOPS.iter().enumerate() {
            let y = if fade_to_bottom {
                rect.top() + h * t
            } else {
                rect.bottom() - h * t
            };
            let col = if alpha == 0 {
                Color32::TRANSPARENT
            } else if alpha == 255 {
                Color32::from_rgb(r, g, b)
            } else {
                Color32::from_rgba_unmultiplied(r, g, b, alpha)
            };
            mesh.colored_vertex(pos2(rect.left(), y), col);
            mesh.colored_vertex(pos2(rect.right(), y), col);
            if idx > 0 {
                let prev = ((idx - 1) * 2) as u32;
                let curr = (idx * 2) as u32;
                mesh.add_triangle(prev, prev + 1, curr + 1);
                mesh.add_triangle(prev, curr + 1, curr);
            }
        }
    });
}

/// Crisp painted 7.5×4px vector chevron replacing blurry monospace `▾`/`▴` glyphs.
fn paint_scroll_chevron(painter: &egui::Painter, center: egui::Pos2, down: bool, color: Color32) {
    let half_w = 3.75_f32;
    let half_h = 2.0_f32;
    let (y_edge, y_tip) = if down {
        (center.y - half_h, center.y + half_h)
    } else {
        (center.y + half_h, center.y - half_h)
    };
    let pts = vec![
        pos2(center.x - half_w, y_edge),
        pos2(center.x, y_tip),
        pos2(center.x + half_w, y_edge),
    ];
    painter.add(egui::Shape::line(pts, Stroke::new(1.4_f32, color)));
}

/// Variant of `drawer_scroll_body` that can deterministically reset its vertical
/// scroll position to `0.0` (clearing offset, target animation, and velocity) and
/// renders any top/bottom scroll-navigation pills inside dedicated non-overlapping
/// strips strictly outside the scroll viewport so prose is never obscured.
pub(super) fn drawer_scroll_body_resettable(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash,
    top_margin: i8,
    bottom_margin: i8,
    reset_to_top: bool,
    add_contents: impl FnOnce(&mut Ui),
) {
    const TOP_STRIP_H: f32 = 24.0_f32;
    const BOTTOM_STRIP_H: f32 = 26.0_f32;

    let avail = ui.available_rect_before_wrap().intersect(ui.clip_rect());
    if !avail.is_finite()
        || !avail.is_positive()
        || avail.height() <= 1.0_f32
        || avail.width() <= 1.0_f32
    {
        return;
    }
    let body_w = avail.width();
    let body_h = avail.height();
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let salt_id = egui::Id::new(&id_salt);
    let nudge_id = ui.id().with(("drawer-scroll-nudge", salt_id));
    let hints_id = ui.id().with(("drawer-scroll-hints", salt_id));
    let (prev_top, prev_bottom) = if reset_to_top {
        (false, false)
    } else {
        ui.ctx()
            .data(|d| d.get_temp::<(bool, bool)>(hints_id))
            .unwrap_or((false, false))
    };

    ui.allocate_ui_with_layout(
        vec2(body_w, body_h),
        egui::Layout::top_down(egui::Align::Min),
        |ui| {
            ui.set_width(body_w);
            ui.set_max_width(body_w);
            ui.visuals_mut().clip_rect_margin = 0.0_f32;
            let outer_r = ui.max_rect().intersect(ui.clip_rect());
            if !outer_r.is_positive() || !outer_r.is_finite() {
                return;
            }
            ui.set_clip_rect(outer_r);

            let actual_h = outer_r.height();
            let allow_strips = outer_r.width() >= 72.0_f32 && actual_h >= 96.0_f32;
            let show_top = allow_strips && prev_top && !reset_to_top;
            let show_bottom = allow_strips && prev_bottom;
            let top_h = if show_top { TOP_STRIP_H } else { 0.0_f32 };
            let bottom_h = if show_bottom { BOTTOM_STRIP_H } else { 0.0_f32 };

            let scroll_top = (outer_r.top() + top_h).min(outer_r.bottom());
            let scroll_bottom = (outer_r.bottom() - bottom_h)
                .max(scroll_top + 40.0_f32)
                .min(outer_r.bottom());
            let scroll_rect = egui::Rect::from_min_max(
                pos2(outer_r.left(), scroll_top),
                pos2(outer_r.right(), scroll_bottom.max(scroll_top)),
            );
            let scroll_w = scroll_rect.width().max(40.0_f32);
            let scroll_h = scroll_rect.height().max(1.0_f32);

            let mut real_content_h = 0.0_f32;
            let scroll_out = ui
                .scope_builder(
                    egui::UiBuilder::new()
                        .id_salt(("drawer-scroll-vp", salt_id))
                        .max_rect(scroll_rect),
                    |ui| {
                        ui.set_width(scroll_w);
                        ui.set_max_width(scroll_w);
                        ui.visuals_mut().clip_rect_margin = 0.0_f32;
                        ui.set_clip_rect(scroll_rect);

                        let scroll_id = ui.make_persistent_id(salt_id);
                        let mut scroll = egui::ScrollArea::vertical()
                            .id_salt(&id_salt)
                            .max_width(scroll_w)
                            .max_height(scroll_h)
                            .auto_shrink([false, false])
                            .scroll_source(egui::scroll_area::ScrollSource {
                                scroll_bar: true,
                                drag: false,
                                mouse_wheel: true,
                            });
                        if reset_to_top {
                            ui.ctx().data_mut(|d| {
                                d.remove_temp::<f32>(nudge_id);
                            });
                            egui::scroll_area::State::default().store(ui.ctx(), scroll_id);
                            scroll = scroll.vertical_scroll_offset(0.0_f32);
                        } else if let Some(off) =
                            ui.ctx().data_mut(|d| d.remove_temp::<f32>(nudge_id))
                        {
                            if off <= 0.0_f32 {
                                egui::scroll_area::State::default().store(ui.ctx(), scroll_id);
                            }
                            scroll = scroll.vertical_scroll_offset(off.max(0.0_f32));
                        }
                        scroll.show(ui, |ui| {
                            let content_top = ui.cursor().top();
                            egui::Frame::new()
                                .inner_margin(egui::Margin {
                                    left: 0,
                                    right: 10,
                                    top: top_margin,
                                    bottom: 0,
                                })
                                .show(ui, |ui| {
                                    let safe_w = ui
                                        .available_width()
                                        .min((ui.clip_rect().right() - ui.cursor().left()).max(40.0_f32))
                                        .min((scroll_w - 12.0_f32).max(40.0_f32))
                                        .max(40.0_f32);
                                    ui.set_width(safe_w);
                                    ui.set_max_width(safe_w);
                                    add_contents(ui);
                                    let real_content_bottom = ui.min_rect().bottom();
                                    real_content_h =
                                        (real_content_bottom - content_top).max(0.0_f32);
                                    let trailing = f32::from(bottom_margin.max(0)) + 8.0_f32;
                                    if trailing > 0.0_f32 {
                                        ui.add_space(trailing);
                                    }
                                });
                        })
                    },
                )
                .inner;

            let overflows_full = real_content_h > actual_h + 4.0_f32;
            let real_max_offset =
                (real_content_h - scroll_out.inner_rect.height()).max(0.0_f32);
            let scroll_max_offset =
                (scroll_out.content_size.y - scroll_out.inner_rect.height()).max(0.0_f32);
            let offset_y = scroll_out.state.offset.y;
            let next_top = if !allow_strips || !overflows_full {
                false
            } else if show_top {
                offset_y > 4.0_f32
            } else {
                offset_y > 12.0_f32
            };
            let next_bottom = allow_strips
                && overflows_full
                && real_max_offset > 4.0_f32
                && offset_y < real_max_offset - 4.0_f32;
            if (next_top, next_bottom) != (prev_top, prev_bottom)
                && request_bounded_convergence_repaint(
                    ui.ctx(),
                    egui::Id::new("drawer-scroll-hints-conv"),
                )
            {
                ui.ctx()
                    .data_mut(|d| d.insert_temp(hints_id, (next_top, next_bottom)));
            }

            let panel_bg = Color32::from_rgb(p.panel.r(), p.panel.g(), p.panel.b());
            let scroll_clip = scroll_rect.intersect(outer_r);

            // 18px 4-stop fade strictly BELOW `Back to top` ramping from 100% opaque `panel_bg` -> 0
            if show_top && next_top {
                let top_fade_h = 18.0_f32.min(scroll_clip.height() * 0.35_f32);
                if top_fade_h > 0.5_f32 && scroll_clip.width() > 0.5_f32 {
                    let fade_rect = egui::Rect::from_min_max(
                        scroll_clip.min,
                        pos2(scroll_clip.right(), scroll_clip.top() + top_fade_h),
                    );
                    paint_vertical_scroll_fade_mesh(
                        &ui.painter().with_clip_rect(scroll_clip),
                        fade_rect,
                        panel_bg,
                        false,
                    );
                }
            }

            // 28px 4-stop fade strictly ABOVE `More` ramping to 100% opaque `panel_bg`
            if show_bottom && next_bottom {
                let bot_fade_h = 28.0_f32.min(scroll_clip.height() * 0.45_f32);
                if bot_fade_h > 0.5_f32 && scroll_clip.width() > 0.5_f32 {
                    let fade_rect = egui::Rect::from_min_max(
                        pos2(scroll_clip.left(), scroll_clip.bottom() - bot_fade_h),
                        scroll_clip.max,
                    );
                    paint_vertical_scroll_fade_mesh(
                        &ui.painter().with_clip_rect(scroll_clip),
                        fade_rect,
                        panel_bg,
                        true,
                    );
                }
            }

            // Dedicated non-overlapping top strip strictly above the scroll viewport
            if show_top {
                let top_rect = egui::Rect::from_min_max(
                    outer_r.min,
                    pos2(outer_r.right(), scroll_top),
                );
                let top_clip = top_rect.intersect(outer_r);
                if top_clip.height() >= 14.0_f32 {
                    let painter = ui.painter().with_clip_rect(top_clip);
                    painter.rect_filled(top_rect, 0.0_f32, panel_bg);
                    painter.line_segment(
                        [
                            pos2(top_rect.left(), top_rect.bottom() - 0.5_f32),
                            pos2(top_rect.right(), top_rect.bottom() - 0.5_f32),
                        ],
                        Stroke::new(0.85_f32, p.hairline),
                    );
                    let galley = egui::WidgetText::from(design::mono_bold("Back to top", 9.5_f32))
                        .into_galley(
                            ui,
                            Some(egui::TextWrapMode::Extend),
                            f32::INFINITY,
                            egui::TextStyle::Small,
                        );
                    let gsz = galley.size();
                    let chev_zone = 10.0_f32;
                    let pill_w = (gsz.x + chev_zone + 14.0_f32)
                        .ceil()
                        .min((top_rect.width() - 8.0_f32).max(24.0_f32));
                    let pill_h = 18.0_f32;
                    let pill_rect = egui::Rect::from_center_size(
                        pos2(top_rect.center().x, top_rect.center().y - 0.5_f32),
                        vec2(pill_w.max(24.0_f32), pill_h),
                    );
                    let hit_rect = egui::Rect::from_center_size(
                        pill_rect.center(),
                        vec2(
                            (pill_w + 10.0_f32).min(top_rect.width()),
                            22.0_f32.min(top_rect.height()),
                        ),
                    )
                    .intersect(top_clip);
                    let resp = ui
                        .interact(hit_rect, nudge_id.with("top-btn"), Sense::click())
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Jump back to the top");
                    let hovered = resp.hovered() || resp.has_focus();
                    let fill = if hovered {
                        dual_wash(p, dark, p.accent)
                    } else {
                        p.field
                    };
                    let fill = Color32::from_rgb(fill.r(), fill.g(), fill.b());
                    let ink = if hovered {
                        p.ink_on(p.accent, fill)
                    } else {
                        p.ink_on(p.muted, fill)
                    };
                    let border = if hovered {
                        dual_border(p, dark, p.accent)
                    } else {
                        p.border
                    };
                    painter.rect(
                        pill_rect,
                        egui::CornerRadius::same(9),
                        fill,
                        Stroke::new(0.8_f32, border),
                        egui::StrokeKind::Inside,
                    );
                    let content_w = chev_zone + gsz.x;
                    let content_left = pill_rect.center().x - content_w * 0.5_f32;
                    paint_scroll_chevron(
                        &painter,
                        pos2(content_left + 3.0_f32, pill_rect.center().y),
                        false,
                        ink,
                    );
                    painter.galley(
                        pos2(
                            content_left + chev_zone,
                            pill_rect.center().y - gsz.y * 0.5_f32,
                        ),
                        galley,
                        ink,
                    );
                    if resp.clicked() {
                        ui.ctx().data_mut(|d| d.insert_temp(nudge_id, 0.0_f32));
                        ui.ctx().request_repaint();
                    }
                }
            }

            // Dedicated non-overlapping solid bottom footer strip strictly below the
            // 28px 100%-opaque fade (no redundant top seam line so composers below never
            // show a double horizontal divider seam).
            if show_bottom {
                let bottom_rect = egui::Rect::from_min_max(
                    pos2(outer_r.left(), scroll_bottom),
                    outer_r.max,
                );
                let bottom_clip = bottom_rect.intersect(outer_r);
                if bottom_clip.height() >= 1.0_f32 {
                    let painter = ui.painter().with_clip_rect(bottom_clip);
                    painter.rect_filled(bottom_rect, 0.0_f32, panel_bg);
                    if next_bottom && bottom_clip.height() >= 18.0_f32 {
                        let galley = egui::WidgetText::from(design::mono_bold("More", 9.5_f32))
                            .into_galley(
                                ui,
                                Some(egui::TextWrapMode::Extend),
                                f32::INFINITY,
                                egui::TextStyle::Small,
                            );
                        let gsz = galley.size();
                        let chev_zone = 10.0_f32;
                        let pill_w = (gsz.x + chev_zone + 14.0_f32)
                            .ceil()
                            .min((bottom_rect.width() - 8.0_f32).max(24.0_f32));
                        let pill_h = 18.0_f32;
                        let pill_rect = egui::Rect::from_center_size(
                            pos2(bottom_rect.center().x, bottom_rect.center().y),
                            vec2(pill_w.max(24.0_f32), pill_h),
                        );
                        let hit_h = 24.0_f32.min((bottom_rect.height() - 2.0_f32).max(22.0_f32));
                        let hit_rect = egui::Rect::from_center_size(
                            pill_rect.center(),
                            vec2((pill_w + 10.0_f32).min(bottom_rect.width()), hit_h),
                        )
                        .intersect(bottom_clip);
                        let resp = ui
                            .interact(hit_rect, nudge_id.with("more-btn"), Sense::click())
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text("Scroll down to see more");
                        let hovered = resp.hovered() || resp.has_focus();
                        let fill = if hovered {
                            dual_wash(p, dark, p.accent)
                        } else {
                            p.field
                        };
                        let fill = Color32::from_rgb(fill.r(), fill.g(), fill.b());
                        let ink = if hovered {
                            p.ink_on(p.accent, fill)
                        } else {
                            p.ink_on(p.muted, fill)
                        };
                        let border = if hovered {
                            dual_border(p, dark, p.accent)
                        } else {
                            p.border
                        };
                        painter.rect(
                            pill_rect,
                            egui::CornerRadius::same(9),
                            fill,
                            Stroke::new(0.8_f32, border),
                            egui::StrokeKind::Inside,
                        );
                        let content_w = chev_zone + gsz.x;
                        let content_left = pill_rect.center().x - content_w * 0.5_f32;
                        paint_scroll_chevron(
                            &painter,
                            pos2(content_left + 3.0_f32, pill_rect.center().y + 0.25_f32),
                            true,
                            ink,
                        );
                        painter.galley(
                            pos2(
                                content_left + chev_zone,
                                pill_rect.center().y - gsz.y * 0.5_f32,
                            ),
                            galley,
                            ink,
                        );
                        if resp.clicked() {
                            let step = (scroll_h * 0.65_f32).max(110.0_f32);
                            let raw = offset_y + step;
                            let next = if real_max_offset - raw < 24.0_f32 {
                                scroll_max_offset
                            } else {
                                raw.min(scroll_max_offset)
                            };
                            ui.ctx().data_mut(|d| d.insert_temp(nudge_id, next));
                            ui.ctx().request_repaint();
                        }
                    }
                }
            }
        },
    );
}

fn format_elapsed_ms(ms: Option<u64>) -> Option<String> {
    ms.map(fmt::format_elapsed_ms)
}

fn non_empty(s: &str) -> Option<&str> {
    let t = s.trim();
    (!t.is_empty()).then_some(t)
}

fn utf8_tail_ellipsis(text: &str, max_chars: usize, keep_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.len() <= max_chars {
        return trimmed.to_owned();
    }
    let mut rev = trimmed.char_indices().rev();
    let mut keep_start: Option<usize> = None;
    let mut exceeded = false;
    for seen in 1..=max_chars.saturating_add(1) {
        let Some((byte_idx, _)) = rev.next() else {
            break;
        };
        if seen == keep_chars {
            keep_start = Some(byte_idx);
        }
        if seen > max_chars {
            exceeded = true;
            break;
        }
    }
    if exceeded {
        if let Some(start) = keep_start {
            // Advance to a clean whitespace boundary so we never slice mid-word (e.g. `…eritas's`).
            let tail = &trimmed[start..];
            let starts_clean = start == 0
                || trimmed[..start]
                    .chars()
                    .next_back()
                    .is_some_and(char::is_whitespace);
            let slice = if starts_clean {
                tail.trim_start()
            } else if let Some(ws_pos) = tail
                .char_indices()
                .take(28)
                .find(|&(_, c)| c.is_whitespace())
                .map(|(i, _)| i)
            {
                let after = tail[ws_pos..].trim_start();
                if after.is_empty() {
                    tail.trim_start()
                } else {
                    after
                }
            } else {
                tail.trim_start()
            };
            return format!("…{slice}");
        }
    }
    trimmed.to_owned()
}

fn count_label(n: usize, singular: &str, plural: &str) -> String {
    format!("{n} {}", if n == 1 { singular } else { plural })
}

fn is_box_drawing_char(c: char) -> bool {
    matches!(c, '\u{2500}'..='\u{257F}' | '❱' | '❯')
}

fn strip_ansi_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for esc in chars.by_ref() {
                if ('@'..='~').contains(&esc) {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn find_ascii_ci(haystack: &str, needle_lower: &str) -> Option<usize> {
    let nlen = needle_lower.len();
    if nlen == 0 || haystack.len() < nlen {
        return None;
    }
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    for i in 0..=h.len() - nlen {
        if haystack.is_char_boundary(i)
            && h[i..i + nlen]
                .iter()
                .zip(n.iter())
                .all(|(a, b)| a.to_ascii_lowercase() == *b)
        {
            return Some(i);
        }
    }
    None
}

/// Detect Rich/ASCII numbered traceback frame markers such as `| 307 |`.
fn find_numbered_frame_marker(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'|' {
            let start = i;
            i += 1;
            while i < bytes.len() && bytes[i] == b' ' {
                i += 1;
            }
            let digit_start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let digits = i - digit_start;
            if (1..=6).contains(&digits) {
                while i < bytes.len() && bytes[i] == b' ' {
                    i += 1;
                }
                if i < bytes.len() && bytes[i] == b'|' {
                    return Some(start);
                }
            }
            continue;
        }
        i += 1;
    }
    None
}

fn clean_inline_noise(text: &str) -> String {
    let mut stripped = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = find_numbered_frame_marker(rest) {
        stripped.push_str(&rest[..pos]);
        stripped.push(' ');
        let after_first = &rest[pos + 1..];
        if let Some(close) = after_first.find('|') {
            rest = &after_first[close + 1..];
        } else {
            rest = "";
            break;
        }
    }
    stripped.push_str(rest);

    let mut out = String::with_capacity(stripped.len());
    let mut prev_space = false;
    for c in stripped.chars() {
        if is_box_drawing_char(c) || c == '\r' || c == '\n' || c == '\t' {
            if !out.is_empty() {
                prev_space = true;
            }
            continue;
        }
        if c.is_whitespace() {
            if !out.is_empty() {
                prev_space = true;
            }
            continue;
        }
        if prev_space {
            out.push(' ');
            prev_space = false;
        }
        out.push(c);
    }
    out.trim().to_owned()
}

fn looks_like_python_exception_line(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty()
        || t.chars().any(is_box_drawing_char)
        || find_numbered_frame_marker(t).is_some()
    {
        return false;
    }
    let Some((head, msg)) = t.split_once(':') else {
        return false;
    };
    let head = head.trim();
    if head.is_empty() || head.contains(' ') || msg.trim().is_empty() {
        return false;
    }
    let leaf = head.rsplit('.').next().unwrap_or(head);
    leaf.ends_with("Error")
        || leaf.ends_with("Exception")
        || leaf.ends_with("Interrupt")
        || leaf.ends_with("Warning")
}

fn is_noise_only_line(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return true;
    }
    if t.starts_with("Traceback (")
        || t.starts_with("File \"")
        || t.starts_with("During handling of the above exception")
        || t.starts_with("The above exception was the direct cause")
        || t.starts_with("===")
        || t.starts_with("---")
        || t.starts_with("^^^")
        || t.starts_with("~~~")
        || t.starts_with('|')
        || t.chars().next().is_some_and(is_box_drawing_char)
        || find_numbered_frame_marker(t).is_some()
    {
        return true;
    }
    let lower = t.to_ascii_lowercase();
    lower.starts_with("[kernel-proxy] starting")
        || lower.starts_with("[kernel-proxy] listening")
        || lower.starts_with("proxycommand=")
        || lower.starts_with("log tail:")
        || !t.chars().any(char::is_alphanumeric)
}

/// Sanitize raw Python Rich traceback box-drawing (`| 307 |`, `└───`, `╭───`)
/// and raw proxy startup tails into a crisp human summary.
/// Returns `(clean_summary, had_raw_diagnostics)`.
pub(super) fn sanitize_diagnostic_text(raw: &str) -> (String, bool) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (String::new(), false);
    }
    let no_ansi = strip_ansi_escapes(trimmed);
    let has_ansi = no_ansi != trimmed;
    let s = no_ansi.as_str();

    let mut cut: Option<usize> = None;
    let mut consider = |idx: Option<usize>| {
        if let Some(i) = idx {
            cut = Some(cut.map_or(i, |cur| cur.min(i)));
        }
    };
    for marker in [
        "log tail:",
        "traceback (most recent call last)",
        "=== jupyter kernel proxy",
        "=== openssh",
        "[kernel-proxy]",
        "kernel-proxy:",
        "proxycommand=",
        "\n  file \"",
        "\nfile \"",
    ] {
        consider(find_ascii_ci(s, marker));
    }
    consider(
        s.char_indices()
            .find(|&(_, c)| is_box_drawing_char(c))
            .map(|(i, _)| i),
    );
    consider(find_numbered_frame_marker(s));

    let has_multiline = s.contains('\n');
    let had_noise = has_ansi || cut.is_some();

    if !had_noise {
        if !has_multiline {
            return (trimmed.to_owned(), false);
        }
        let collapsed = clean_inline_noise(s);
        let changed = collapsed != trimmed;
        return (collapsed, changed);
    }

    let lead_raw = match cut {
        Some(idx) => &s[..idx],
        None => s.lines().next().unwrap_or(s),
    };
    let lead = clean_inline_noise(lead_raw)
        .trim_end_matches([':', '·', '-', '—', '–', '(', '[', ' '])
        .trim()
        .to_owned();

    let mut root_cause: Option<String> = None;
    for line in s.lines().rev() {
        if looks_like_python_exception_line(line) {
            let cleaned = clean_inline_noise(line)
                .trim_end_matches([')', ']'])
                .trim()
                .to_owned();
            if !cleaned.is_empty() {
                root_cause = Some(cleaned);
                break;
            }
        }
    }
    // Also recover trailing `SomeError: ...` from single-line flattened tracebacks.
    if root_cause.is_none() {
        if let Some(last_box_end) = s
            .char_indices()
            .rev()
            .find(|&(_, c)| is_box_drawing_char(c) || c == '|')
            .map(|(i, c)| i + c.len_utf8())
        {
            let tail = s[last_box_end..].trim().trim_end_matches([')', ']']).trim();
            if looks_like_python_exception_line(tail) {
                let cleaned = clean_inline_noise(tail);
                if !cleaned.is_empty() {
                    root_cause = Some(cleaned);
                }
            }
        }
    }
    if root_cause.is_none() && lead.is_empty() {
        for line in s.lines().rev() {
            if !is_noise_only_line(line) {
                let cleaned = clean_inline_noise(line);
                let cleaned = cleaned
                    .strip_prefix("[kernel-proxy]")
                    .or_else(|| cleaned.strip_prefix("kernel-proxy"))
                    .map_or(cleaned.as_str(), str::trim)
                    .trim_start_matches([':', '-', ' '])
                    .to_owned();
                if !cleaned.is_empty() {
                    root_cause = Some(cleaned);
                    break;
                }
            }
        }
    }

    let summary = match (lead.is_empty(), root_cause) {
        (false, Some(rc)) => {
            if contains_ascii_ci(&lead, &rc) {
                lead
            } else {
                let lead_stem = lead.trim_end_matches('.');
                format!("{lead_stem} — {rc}")
            }
        }
        (false, None) => lead,
        (true, Some(rc)) => rc,
        (true, None) => {
            let fallback = clean_inline_noise(s);
            if fallback.is_empty() {
                "Paused due to a runner or proxy error".to_owned()
            } else {
                fallback
            }
        }
    };

    (summary, true)
}

/// Remove redundant `control_changed` entries emitted in the same transaction
/// as a `runner_failure` for the same work & target.
pub(super) fn dedup_timeline_indices(
    model: &StageModel,
    raw: Vec<usize>,
    limit: usize,
) -> Vec<usize> {
    let mut runner_failures: Vec<(&str, &str, i64)> = Vec::new();
    for &idx in &raw {
        if let Some(e) = model.timeline.get(idx) {
            if e.kind == "runner_failure" {
                runner_failures.push((e.work.as_str(), e.target.as_str(), e.created));
            }
        }
    }
    let mut out = Vec::with_capacity(raw.len().min(limit));
    for idx in raw {
        let Some(e) = model.timeline.get(idx) else {
            continue;
        };
        if e.kind == "control_changed"
            && e.actor == "runtime"
            && runner_failures.iter().any(|&(w, t, ts)| {
                w == e.work.as_str()
                    && t == e.target.as_str()
                    && (ts - e.created).abs() <= 2
            })
        {
            continue;
        }
        out.push(idx);
        if out.len() >= limit {
            break;
        }
    }
    out
}

fn format_timeline_entry_summary(entry: &Entry) -> String {
    let summary = entry.summary.trim();
    match entry.kind.as_str() {
        "runner_failure" => {
            let raw_detail = non_empty(&entry.full_text).unwrap_or_else(|| {
                summary
                    .strip_prefix("Runner failure · ")
                    .or_else(|| summary.strip_prefix("Runner failure"))
                    .unwrap_or(summary)
            });
            let (clean, _) = sanitize_diagnostic_text(raw_detail);
            if clean.is_empty() || clean.eq_ignore_ascii_case("Runner failure") {
                "Runner failure".to_owned()
            } else {
                format!("Runner failure · {clean}")
            }
        }
        "provider_failure" => {
            let raw_detail = non_empty(&entry.full_text).unwrap_or_else(|| {
                summary
                    .strip_prefix("Provider failure · ")
                    .or_else(|| summary.strip_prefix("Provider failure"))
                    .unwrap_or(summary)
            });
            let (clean, _) = sanitize_diagnostic_text(raw_detail);
            if clean.is_empty() || clean.eq_ignore_ascii_case("Provider failure") {
                "Provider failure".to_owned()
            } else {
                format!("Provider failure · {clean}")
            }
        }
        "control_changed" => {
            let raw_detail = non_empty(&entry.full_text)
                .filter(|ft| {
                    !ft.eq_ignore_ascii_case("control changed")
                        && !ft.starts_with("control changed · ")
                })
                .unwrap_or_else(|| {
                    summary
                        .strip_prefix("control changed · ")
                        .or_else(|| summary.strip_prefix("Control changed · "))
                        .or_else(|| summary.strip_prefix("control changed"))
                        .or_else(|| summary.strip_prefix("Control changed"))
                        .unwrap_or(summary)
                });
            let (clean, _) = sanitize_diagnostic_text(raw_detail);
            if clean.is_empty() || clean.eq_ignore_ascii_case("control changed") {
                "Control changed".to_owned()
            } else {
                format!("Control changed · {clean}")
            }
        }
        _ => {
            let normalized = if let Some(rest) = summary.strip_prefix("control changed") {
                format!("Control changed{rest}")
            } else {
                summary.to_owned()
            };
            let (clean, had_noise) = sanitize_diagnostic_text(&normalized);
            if had_noise {
                clean
            } else {
                normalized
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Editorial framing primitives (WCAG AA compliant in Graphite Dark & Paper Light)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn heading(
    ui: &mut Ui,
    eyebrow: &str,
    eyebrow_tone: Option<Color32>,
    breadcrumb: Option<&str>,
    title: &str,
    focus: &mut Focus,
    actions: &mut Actions,
    show_clear: bool,
) {
    heading_with_link(
        ui,
        eyebrow,
        eyebrow_tone,
        breadcrumb,
        None,
        title,
        focus,
        actions,
        show_clear,
    );
}

#[allow(clippy::too_many_arguments)]
fn heading_with_link(
    ui: &mut Ui,
    eyebrow: &str,
    eyebrow_tone: Option<Color32>,
    breadcrumb: Option<&str>,
    breadcrumb_focus: Option<Focus>,
    title: &str,
    focus: &mut Focus,
    actions: &mut Actions,
    show_clear: bool,
) {
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let row_w = ui
        .available_width()
        .min(ui.clip_rect().width())
        .max(80.0_f32);
    ui.allocate_ui_with_layout(
        vec2(row_w, 22.0_f32),
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            ui.set_width(row_w);
            ui.spacing_mut().item_spacing.x = 4.0_f32;
            let paint_icon_btn = |ui: &mut Ui, glyph: &str, tip: &str| -> bool {
                let (rect, resp) =
                    ui.allocate_exact_size(vec2(22.0_f32, 20.0_f32), Sense::click());
                let resp = resp
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(tip);
                let hot = resp.hovered() || resp.has_focus();
                let fill = if hot { p.hover } else { Color32::TRANSPARENT };
                let border = if hot {
                    Stroke::new(0.85_f32, p.border)
                } else {
                    Stroke::new(0.75_f32, if dark { p.hairline } else { p.border })
                };
                ui.painter().rect(
                    rect,
                    5.0_f32,
                    fill,
                    border,
                    egui::StrokeKind::Inside,
                );
                ui.painter().text(
                    rect.center(),
                    egui::Align2::CENTER_CENTER,
                    glyph,
                    FontId::proportional(13.5_f32),
                    if hot { p.text } else { p.muted },
                );
                resp.clicked()
            };
            if paint_icon_btn(ui, "›", "Collapse focus drawer for more Stage space") {
                actions.push(Action::ToggleDrawer);
            }
            if show_clear && paint_icon_btn(ui, "×", "Clear focus (Esc)") {
                *focus = Focus::None;
            }
            ui.add_space(4.0_f32);

            let left_w = ui.available_width().max(0.0_f32);
            ui.allocate_ui_with_layout(
                vec2(left_w, 22.0_f32),
                egui::Layout::left_to_right(egui::Align::Center),
                |ui| {
                    ui.set_max_width(left_w);
                    ui.set_clip_rect(ui.clip_rect().intersect(ui.max_rect()));
                    ui.spacing_mut().item_spacing.x = 5.0_f32;

                    let eye_col = eyebrow_tone.map_or(p.muted_subtle(), |c| p.ink(c));
                    let eye_g = egui::WidgetText::from(
                        design::caption(eyebrow, eye_col),
                    )
                    .into_galley(
                        ui,
                        Some(egui::TextWrapMode::Truncate),
                        left_w.max(1.0_f32),
                        egui::FontSelection::Default,
                    );
                    let eye_sz = eye_g.size();
                    let (eye_r, eye_resp) = ui.allocate_exact_size(
                        vec2(eye_sz.x.min(left_w).ceil().max(1.0_f32), 20.0_f32),
                        Sense::hover(),
                    );
                    ui.painter().galley(
                        pos2(eye_r.left(), eye_r.center().y - eye_sz.y * 0.5_f32),
                        eye_g,
                        eye_col,
                    );

                    if let Some(crumb) = breadcrumb.map(str::trim).filter(|s| !s.is_empty()) {
                        let rem_w = ui.available_width().max(0.0_f32);
                        let mut painted_crumb = false;

                        if let Some(short_ts) = crumb.strip_suffix(" UTC") {
                            let candidate = if rem_w >= 84.0_f32 {
                                Some(crumb)
                            } else if rem_w >= 44.0_f32 {
                                Some(short_ts.trim())
                            } else {
                                None
                            };
                            if let Some(ts_txt) = candidate.filter(|s| !s.is_empty()) {
                                let text = format!("· {ts_txt}");
                                let g = egui::WidgetText::from(
                                    RichText::new(&text)
                                        .monospace()
                                        .size(10.5_f32)
                                        .color(p.muted),
                                )
                                .into_galley(
                                    ui,
                                    Some(egui::TextWrapMode::Extend),
                                    f32::INFINITY,
                                    egui::FontSelection::Default,
                                );
                                let gsz = g.size();
                                if gsz.x <= rem_w + 0.5_f32 {
                                    let (pr, presp) = ui.allocate_exact_size(
                                        vec2(gsz.x.ceil(), 20.0_f32),
                                        Sense::hover(),
                                    );
                                    ui.painter().galley(
                                        pos2(pr.left(), pr.center().y - gsz.y * 0.5_f32),
                                        g,
                                        p.muted,
                                    );
                                    if ts_txt != crumb {
                                        presp.on_hover_text(crumb);
                                    }
                                    painted_crumb = true;
                                }
                            }
                        } else if rem_w >= 54.0_f32 {
                            let pad_x = 7.0_f32;
                            let max_text_w = (rem_w - pad_x * 2.0_f32).max(16.0_f32);
                            let clickable = breadcrumb_focus.is_some();
                            let sense = if clickable {
                                Sense::click()
                            } else {
                                Sense::hover()
                            };
                            let (base_fill, hover_fill, ink) = if clickable {
                                let bf = p.panel.lerp_to_gamma(
                                    p.accent,
                                    if dark { 0.11_f32 } else { 0.075_f32 },
                                );
                                let hf = p.panel.lerp_to_gamma(
                                    p.accent,
                                    if dark { 0.19_f32 } else { 0.13_f32 },
                                );
                                (bf, hf, p.ink_on(p.accent, bf))
                            } else {
                                (p.header, p.header, p.ink_on(p.muted, p.header))
                            };
                            let draw_g = egui::WidgetText::from(
                                design::medium(crumb, 11.0_f32).color(ink),
                            )
                            .into_galley(
                                ui,
                                Some(egui::TextWrapMode::Truncate),
                                max_text_w,
                                egui::FontSelection::Default,
                            );
                            let gsz = draw_g.size();
                            let pill_w = (gsz.x.min(max_text_w) + pad_x * 2.0_f32)
                                .ceil()
                                .min(rem_w);
                            let (pr, mut presp) = ui.allocate_exact_size(
                                vec2(pill_w.max(1.0_f32), 20.0_f32),
                                sense,
                            );
                            if clickable {
                                presp = presp.on_hover_cursor(egui::CursorIcon::PointingHand);
                            }
                            let hot = clickable && (presp.hovered() || presp.has_focus());
                            let draw_fill = if hot { hover_fill } else { base_fill };
                            let draw_border = if clickable {
                                if hot {
                                    dual_border(p, dark, p.accent)
                                } else {
                                    ink.gamma_multiply(0.42_f32)
                                }
                            } else if dark {
                                p.hairline
                            } else {
                                p.border
                            };
                            let painter = ui.painter().with_clip_rect(pr.intersect(ui.clip_rect()));
                            painter.rect(
                                pr,
                                6.0_f32,
                                draw_fill,
                                Stroke::new(0.8_f32, draw_border),
                                egui::StrokeKind::Inside,
                            );
                            painter.galley(
                                pos2(pr.left() + pad_x, pr.center().y - gsz.y * 0.5_f32),
                                draw_g,
                                ink,
                            );
                            let presp = presp.on_hover_ui(|ui| {
                                if clickable {
                                    ui.label(format!("{crumb}\nClick to focus work"));
                                } else {
                                    ui.label(crumb);
                                }
                            });
                            if presp.clicked() {
                                if let Some(target_focus) = breadcrumb_focus {
                                    *focus = target_focus;
                                }
                            }
                            painted_crumb = true;
                        }

                        if !painted_crumb {
                            eye_resp.on_hover_text(crumb);
                        }
                    }
                },
            );
        },
    );
    if !title.is_empty() {
        ui.add_space(2.0_f32);
        ui.add(
            egui::Label::new(design::semibold(title, theme::HEADING_TEXT).color(p.text)).wrap(),
        );
    }
    ui.add_space(6.0_f32);
}

fn section(ui: &mut Ui, label: &str) {
    section_with_meta(ui, label, None);
}

fn section_with_meta(ui: &mut Ui, label: &str, meta: Option<&str>) {
    let p = theme::palette(ui);
    ui.add_space(12.0_f32);
    if let Some(m) = meta.filter(|s| !s.is_empty()) {
        egui::Sides::new().shrink_left().spacing(6.0_f32).show(
            ui,
            |ui| {
                design::quiet_section_label(ui, label);
            },
            |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(m)
                            .monospace()
                            .size(10.0_f32)
                            .color(p.muted_subtle()),
                    )
                    .wrap_mode(egui::TextWrapMode::Extend),
                );
            },
        );
    } else {
        design::quiet_section_label(ui, label);
    }
    ui.add_space(4.0_f32);
}

fn editorial_card(ui: &mut Ui, tone: Option<Color32>, body: impl FnOnce(&mut Ui)) {
    let _ = design::editorial_card(ui, tone, |ui| {
        let card_w = ui
            .available_width()
            .min((ui.clip_rect().right() - ui.cursor().left()).max(40.0_f32))
            .max(40.0_f32);
        ui.set_width(card_w);
        ui.set_max_width(card_w);
        body(ui);
    });
}

fn drawer_markdown(ui: &mut Ui, text: &str) {
    ui.scope(|ui| {
        ui.style_mut()
            .text_styles
            .insert(egui::TextStyle::Body, FontId::proportional(13.0_f32));
        ui.style_mut()
            .text_styles
            .insert(egui::TextStyle::Monospace, FontId::monospace(11.5_f32));
        theme::message_body(ui, text);
    });
}

fn drawer_message_markdown(ui: &mut Ui, text: &str, body_size: f32) {
    ui.scope(|ui| {
        ui.style_mut()
            .text_styles
            .insert(egui::TextStyle::Body, FontId::proportional(body_size));
        ui.style_mut().text_styles.insert(
            egui::TextStyle::Monospace,
            FontId::monospace((body_size - 1.5_f32).max(10.0_f32)),
        );
        document::message_markdown(ui, text);
    });
}

fn drawer_file_markdown(ui: &mut Ui, text: &str, base_dir: Option<&Path>) {
    ui.scope(|ui| {
        ui.style_mut()
            .text_styles
            .insert(egui::TextStyle::Body, FontId::proportional(12.5_f32));
        ui.style_mut()
            .text_styles
            .insert(egui::TextStyle::Monospace, FontId::monospace(11.0_f32));
        document::markdown_at(ui, text, base_dir);
    });
}

fn clickable_card(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash,
    tone: Option<Color32>,
    selected: bool,
    body: impl FnOnce(&mut Ui),
) -> egui::Response {
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    // Reserve background slot BEFORE painting card contents so hover tint never washes out text.
    let bg_slot = ui.painter().add(egui::Shape::Noop);
    let inner = egui::Frame::new()
        .fill(Color32::TRANSPARENT)
        .stroke(Stroke::NONE)
        .corner_radius(8)
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            let card_w = ui
                .available_width()
                .min((ui.clip_rect().right() - ui.cursor().left()).max(40.0_f32))
                .max(40.0_f32);
            ui.set_width(card_w);
            ui.set_max_width(card_w);
            body(ui);
        });
    let rect = inner.response.rect;
    let id = ui.make_persistent_id(id_salt);
    let resp = ui
        .interact(rect, id, Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let hovered = resp.hovered() || resp.has_focus();
    let fill = if selected {
        p.selection
    } else if hovered {
        let hover_tint = tone.unwrap_or(p.accent);
        p.canvas
            .lerp_to_gamma(hover_tint, if dark { 0.10_f32 } else { 0.065_f32 })
    } else {
        match tone {
            Some(c) => p.canvas.lerp_to_gamma(c, if dark { 0.04_f32 } else { 0.025_f32 }),
            None => p.canvas,
        }
    };
    let stroke = if selected {
        Stroke::new(1.25_f32, tone.map_or(p.accent, |c| p.ink(c)))
    } else if hovered {
        let hover_border = tone
            .map(|c| dual_border(p, dark, c))
            .unwrap_or_else(|| p.border.lerp_to_gamma(p.muted, 0.55_f32));
        Stroke::new(1.0_f32, hover_border)
    } else {
        Stroke::new(1.0_f32, p.border)
    };
    let corner = egui::CornerRadius::same(8);
    ui.painter().set(
        bg_slot,
        egui::Shape::Vec(vec![
            egui::epaint::RectShape::filled(rect, corner, fill).into(),
            egui::epaint::RectShape::stroke(rect, corner, stroke, egui::StrokeKind::Inside).into(),
        ]),
    );
    resp
}

fn status_pill(ui: &mut Ui, text: &str, tone: Color32, with_dot: bool) {
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let fill = dual_wash(p, dark, tone);
    let border = dual_border(p, dark, tone);
    let ink = p.ink_on(tone, fill);
    pill_label(ui, text, fill, border, ink, with_dot.then_some(ink));
}

fn pill_budget_width(ui: &Ui) -> f32 {
    if ui.layout().main_wrap() {
        ui.max_rect()
            .width()
            .min(ui.clip_rect().width())
            .max(48.0_f32)
    } else {
        ui.available_width()
            .min((ui.clip_rect().right() - ui.cursor().left()).max(48.0_f32))
            .max(48.0_f32)
    }
}

pub(super) fn paint_pulse_status_pill(ui: &mut Ui, text: &str, tone: Color32, with_dot: bool) {
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let fill = dual_wash(p, dark, tone);
    let border = dual_border(p, dark, tone);
    let ink = p.ink_on(tone, fill);
    pill_label_sized(ui, text, 11.5_f32, fill, border, ink, with_dot.then_some(ink));
}

fn pill_label(
    ui: &mut Ui,
    text: &str,
    fill: Color32,
    border: Color32,
    ink: Color32,
    dot: Option<Color32>,
) {
    pill_label_sized(ui, text, 11.0_f32, fill, border, ink, dot);
}

fn pill_label_sized(
    ui: &mut Ui,
    text: &str,
    font_size: f32,
    fill: Color32,
    border: Color32,
    ink: Color32,
    dot: Option<Color32>,
) {
    let rich = design::semibold(text, font_size).color(ink);
    let pad_l = if dot.is_some() { 14.0_f32 } else { 7.0_f32 };
    let pad_r = 7.0_f32;
    let pad_y = 2.5_f32;
    let max_text_w = (pill_budget_width(ui) - pad_l - pad_r).max(24.0_f32);
    let galley = egui::WidgetText::from(rich).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        max_text_w,
        egui::FontSelection::Default,
    );
    let size = vec2(
        (galley.size().x + pad_l + pad_r).ceil(),
        (galley.size().y + pad_y * 2.0_f32).ceil(),
    );
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter();
    painter.rect(
        rect,
        theme::RADIUS_SM,
        fill,
        Stroke::new(0.8_f32, border),
        egui::StrokeKind::Inside,
    );
    if let Some(dc) = dot {
        let c = pos2(rect.left() + 7.5_f32, rect.center().y);
        painter.circle_filled(c, 3.6_f32, dc.gamma_multiply(0.22_f32));
        painter.circle_filled(c, 2.2_f32, dc);
    }
    painter.galley(
        pos2(rect.left() + pad_l, rect.center().y - galley.size().y * 0.5_f32),
        galley,
        ink,
    );
}

fn mono_badge(ui: &mut Ui, text: &str, tone: Color32) {
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let fill = dual_wash(p, dark, tone);
    let border = dual_border(p, dark, tone);
    let ink = p.ink_on(tone, fill);
    let rich = design::mono_bold(text, 10.0_f32).color(ink);
    let max_w = (pill_budget_width(ui) - 10.0_f32).max(24.0_f32);
    let galley = egui::WidgetText::from(rich).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        max_w,
        egui::FontSelection::Default,
    );
    let size = vec2((galley.size().x + 10.0_f32).ceil(), (galley.size().y + 4.0_f32).ceil());
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect(
        rect,
        theme::RADIUS_XS,
        fill,
        Stroke::new(0.75_f32, border),
        egui::StrokeKind::Inside,
    );
    ui.painter().galley(
        pos2(rect.left() + 5.0_f32, rect.center().y - galley.size().y * 0.5_f32),
        galley,
        ink,
    );
}

pub(super) fn workcell_status_tone(wc: &WorkcellSummary, p: theme::Palette) -> Color32 {
    let st = wc.status.trim();
    if wc.is_active {
        if st.eq_ignore_ascii_case("waiting_consultation") || st.eq_ignore_ascii_case("queued") {
            p.amber
        } else {
            TEAL
        }
    } else if st.eq_ignore_ascii_case("completed") {
        theme::GREEN
    } else if st.eq_ignore_ascii_case("failed")
        || st.eq_ignore_ascii_case("cancelled")
        || st.eq_ignore_ascii_case("expired")
        || st.eq_ignore_ascii_case("uncertain")
    {
        CORAL
    } else {
        p.muted
    }
}

pub(super) fn workcell_surface_name(wc: &WorkcellSummary) -> &str {
    non_empty(&wc.surface_label)
        .or_else(|| non_empty(&wc.surface))
        .unwrap_or("ACP Workcell")
}

pub(super) fn workcell_owner_persona<'a>(
    model: &'a StageModel,
    wc: &WorkcellSummary,
    scope_work: Option<&str>,
) -> Option<&'a PersonaNow> {
    if let Some(actor) = non_empty(&wc.actor) {
        let effective_work = scope_work.or_else(|| non_empty(&wc.work));
        if let Some(p) = model.persona_for_scope(actor, effective_work) {
            return Some(p);
        }
    }
    let tid = non_empty(&wc.task_id)?;
    model.personas.iter().find(|p| {
        p.active_workcell
            .as_ref()
            .is_some_and(|w| w.task_id == tid)
            || p.recent_workcell
                .as_ref()
                .is_some_and(|w| w.task_id == tid)
    })
}

pub(super) fn workcell_hover_tooltip(wc: &WorkcellSummary, owner_label: Option<&str>) -> String {
    let surface = workcell_surface_name(wc);
    let status = non_empty(&wc.status)
        .map(humanize_token)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if wc.is_active {
                "Active".to_owned()
            } else {
                "Completed".to_owned()
            }
        });
    let mut lines = vec![format!("{surface} · {status}")];
    if let Some(owner) = owner_label.and_then(non_empty) {
        lines.push(format!("Owner: {owner}"));
    }
    match (
        wc.model_name.as_deref().and_then(non_empty),
        wc.model_id.as_deref().and_then(non_empty),
    ) {
        (Some(name), Some(id)) if !name.eq_ignore_ascii_case(id) => {
            lines.push(format!("Model: {name} ({id})"));
        }
        (Some(name), _) => lines.push(format!("Model: {name}")),
        (None, Some(id)) => lines.push(format!("Model: {id}")),
        (None, None) => {
            if let Some(dm) = wc.display_model().and_then(non_empty) {
                lines.push(format!("Model: {dm}"));
            }
        }
    }
    if let Some(tid) = non_empty(&wc.task_id) {
        lines.push(format!("Task: {tid}"));
    }
    if wc.did_failover() {
        lines.push(format!(
            "Requested: {} -> Actual: {}",
            wc.surface,
            wc.effective_execution_surface()
        ));
        if let Some(reason) = wc.failover_reason.as_deref().and_then(non_empty) {
            lines.push(format!("Failover: {reason}"));
        }
    } else if let Some(transport) = wc.execution_transport.as_deref().and_then(non_empty) {
        lines.push(format!("Transport: {transport}"));
    }
    if let Some(title) = wc.brief_title.as_deref().and_then(non_empty) {
        lines.push(format!("Brief: {}", document::excerpt(title, 140)));
    }
    if wc.updated > 0 {
        lines.push(format!("Updated: {} UTC", clock(wc.updated)));
    }
    lines.join("\n")
}

pub(super) fn paint_model_chip_raw(ui: &mut Ui, raw_model: &str, tone: Color32) -> egui::Response {
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let short = design::short_model_badge(raw_model);
    let label = if short.trim().is_empty() {
        raw_model.trim()
    } else {
        short.as_str()
    };
    let fill = dual_wash(p, dark, tone);
    let border = dual_border(p, dark, tone);
    let ink = p.ink_on(tone, fill);
    let rich = RichText::new(label)
        .monospace()
        .size(theme::CAPTION_TEXT)
        .color(ink);
    let max_w = (pill_budget_width(ui) - 10.0_f32).max(24.0_f32);
    let galley = egui::WidgetText::from(rich).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        max_w,
        egui::FontSelection::Default,
    );
    let size = vec2(
        (galley.size().x + 9.0_f32).ceil(),
        (galley.size().y + 3.0_f32).ceil(),
    );
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect(
        rect,
        theme::RADIUS_XS,
        fill,
        Stroke::new(0.75_f32, border),
        egui::StrokeKind::Inside,
    );
    ui.painter().galley(
        pos2(
            rect.left() + 4.5_f32,
            rect.center().y - galley.size().y * 0.5_f32,
        ),
        galley,
        ink,
    );
    resp
}

#[allow(dead_code)]
pub(super) fn paint_model_chip(
    ui: &mut Ui,
    raw_model: &str,
    route: Option<&str>,
    tone: Color32,
) -> egui::Response {
    let resp = paint_model_chip_raw(ui, raw_model, tone);
    let tip = match route.and_then(non_empty) {
        Some(r) => format!("{r} · {}", raw_model.trim()),
        None => raw_model.trim().to_owned(),
    };
    resp.on_hover_text(tip)
}

#[allow(dead_code)]
pub(super) fn paint_workcell_badge_chip(
    ui: &mut Ui,
    wc: &WorkcellSummary,
    owner_label: Option<&str>,
    p: theme::Palette,
) -> egui::Response {
    let dark = palette_is_dark(p);
    let tone = if wc.did_failover() {
        p.amber
    } else if wc.is_active {
        TEAL
    } else {
        p.muted
    };
    let fill = dual_wash(p, dark, tone);
    let border = dual_border(p, dark, tone);
    let ink = p.ink_on(tone, fill);
    let badge_text = wc.badge_label();
    let rich = design::semibold(&badge_text, theme::CAPTION_TEXT).color(ink);
    let pad_l = if wc.is_active { 12.5_f32 } else { 5.5_f32 };
    let pad_r = 5.5_f32;
    let max_w = (pill_budget_width(ui) - pad_l - pad_r).max(28.0_f32);
    let galley = egui::WidgetText::from(rich).into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        max_w,
        egui::FontSelection::Default,
    );
    let size = vec2(
        (galley.size().x + pad_l + pad_r).ceil(),
        (galley.size().y + 3.0_f32).ceil(),
    );
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter();
    painter.rect(
        rect,
        theme::RADIUS_XS,
        fill,
        Stroke::new(0.75_f32, border),
        egui::StrokeKind::Inside,
    );
    if wc.is_active {
        let dot_c = pos2(rect.left() + 6.5_f32, rect.center().y);
        painter.circle_filled(dot_c, 3.2_f32, ink.gamma_multiply(0.24_f32));
        painter.circle_filled(dot_c, 2.0_f32, ink);
    }
    painter.galley(
        pos2(
            rect.left() + pad_l,
            rect.center().y - galley.size().y * 0.5_f32,
        ),
        galley,
        ink,
    );
    resp.on_hover_text(workcell_hover_tooltip(wc, owner_label))
}

fn secondary_link(ui: &mut Ui, label: &str) -> egui::Response {
    let p = theme::palette(ui);
    let btn = egui::Button::new(RichText::new(label).size(11.5_f32).color(p.muted))
        .fill(Color32::TRANSPARENT)
        .stroke(Stroke::NONE)
        .corner_radius(5);
    ui.add(btn).on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn subtle_expand_button(ui: &mut Ui, label: &str) -> egui::Response {
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let btn = egui::Button::new(RichText::new(label).size(11.5_f32).color(p.muted))
        .fill(Color32::TRANSPARENT)
        .stroke(Stroke::new(0.85_f32, if dark { p.hairline } else { p.border }))
        .corner_radius(6)
        .min_size(vec2(ui.available_width(), 24.0_f32));
    ui.add(btn).on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn compact_action_button(
    ui: &mut Ui,
    label: &str,
    tone: Color32,
    enabled: bool,
) -> egui::Response {
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let is_enabled = enabled && ui.is_enabled();
    let (fill, border, ink) = if !is_enabled {
        (
            if dark { p.field } else { p.header },
            p.border,
            p.muted_subtle(),
        )
    } else {
        let f = dual_wash(p, dark, tone);
        (f, dual_border(p, dark, tone), p.ink_on(tone, f))
    };
    let btn = egui::Button::new(design::semibold(label, 11.5_f32).color(ink))
        .fill(fill)
        .stroke(Stroke::new(0.85_f32, border))
        .corner_radius(6)
        .wrap_mode(egui::TextWrapMode::Extend);
    if !is_enabled {
        ui.add_enabled_ui(false, |ui| {
            if ui.is_visible() {
                ui.set_opacity(1.0_f32);
            }
            ui.add(btn)
        })
        .inner
    } else {
        ui.add(btn).on_hover_cursor(egui::CursorIcon::PointingHand)
    }
}

fn delta_pill_button(
    ui: &mut Ui,
    label: &str,
    tone: Color32,
    active: bool,
    enabled: bool,
) -> egui::Response {
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let (fill, border, ink) = if !enabled {
        (
            Color32::TRANSPARENT,
            if dark { p.hairline } else { p.border },
            p.muted_subtle(),
        )
    } else if active || !dark {
        let f = dual_wash(p, dark, tone);
        (f, dual_border(p, dark, tone), p.ink_on(tone, f))
    } else {
        let f = p.panel.lerp_to_gamma(tone, 0.08_f32);
        (f, p.border, p.ink_on(tone, f))
    };
    let label_rt = if active {
        design::semibold(label, 10.5_f32).color(ink)
    } else {
        design::medium(label, 10.5_f32).color(ink)
    };
    let btn = egui::Button::new(label_rt)
        .fill(fill)
        .stroke(Stroke::new(0.8_f32, border))
        .corner_radius(5)
        .min_size(vec2(0.0_f32, 20.0_f32))
        .wrap_mode(egui::TextWrapMode::Extend);
    let resp = ui
        .scope(|ui| {
            ui.spacing_mut().button_padding = vec2(5.5_f32, 2.0_f32);
            ui.spacing_mut().interact_size = vec2(0.0_f32, 20.0_f32);
            if !enabled {
                ui.add_enabled_ui(false, |ui| {
                    if ui.is_visible() {
                        ui.set_opacity(1.0_f32);
                    }
                    ui.add(btn)
                })
                .inner
            } else {
                ui.add(btn)
            }
        })
        .inner;
    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

fn revision_source_tag(rev: &FileRevision, p: theme::Palette) -> (&'static str, Color32) {
    match &rev.source {
        RevisionSource::Workspace { .. } => ("Shared", p.amber),
        RevisionSource::Asset { .. } => ("Asset", TEAL),
    }
}

fn revision_source_description(rev: &FileRevision) -> &'static str {
    match &rev.source {
        RevisionSource::Workspace { .. } => "Shared workspace edit",
        RevisionSource::Asset { .. } => "Retained asset",
    }
}

fn micro_source_tag(ui: &mut Ui, label: &str, tone: Color32) {
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let fill = dual_wash(p, dark, tone);
    let border = dual_border(p, dark, tone);
    let ink = p.ink_on(tone, fill);
    let rich = design::mono_bold(label, 10.0_f32).color(ink);
    let galley = egui::WidgetText::from(rich).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    let size = vec2(
        (galley.size().x + 7.0_f32).ceil(),
        (galley.size().y + 2.0_f32).ceil(),
    );
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter().rect(
        rect,
        3,
        fill,
        Stroke::new(0.7_f32, border),
        egui::StrokeKind::Inside,
    );
    ui.painter().galley(
        pos2(
            rect.left() + 3.5_f32,
            rect.center().y - galley.size().y * 0.5_f32,
        ),
        galley,
        ink,
    );
}

fn entry_semantic_micro_tag(entry: &Entry, p: theme::Palette) -> Option<(&'static str, Color32)> {
    match entry.kind.as_str() {
        "reply" | "request_reply" => Some(("REPLY", p.accent)),
        "invitation" => Some(("INVITE", p.amber)),
        "invitation_response" => {
            if entry
                .summary
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("declined")
            {
                Some(("DECLINED", CORAL))
            } else {
                Some(("JOINED", theme::GREEN))
            }
        }
        "message"
            if !entry.actor.eq_ignore_ascii_case("user")
                && !entry.target.is_empty()
                && !entry.target.eq_ignore_ascii_case("user")
                && entry.target != entry.actor =>
        {
            Some(("PEER", TEAL))
        }
        "agreement_proposed" | "contribution_proposal" => Some(("PROPOSE", p.purple)),
        "agreement_response" => {
            let lower = entry.summary.trim_start().to_ascii_lowercase();
            let tone = if lower.starts_with("agreement dissent") || lower.contains("dissent") {
                CORAL
            } else if lower.starts_with("agreement withdraw") || lower.contains("withdr") {
                p.muted
            } else if lower.starts_with("agreement endorse") || lower.contains("endorse") {
                theme::GREEN
            } else {
                p.purple
            };
            Some(("AGREE", tone))
        }
        "package_review" => {
            let lower = entry.summary.trim_start().to_ascii_lowercase();
            let tone = if lower.starts_with("review concern") {
                CORAL
            } else if lower.starts_with("review inconclusive") {
                p.amber
            } else if lower.starts_with("review supported") {
                theme::GREEN
            } else {
                TEAL
            };
            Some(("REVIEW", tone))
        }
        "delivery_check" => {
            let tone = if entry
                .summary
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("check failed")
            {
                CORAL
            } else {
                theme::GREEN
            };
            Some(("REVIEW", tone))
        }
        "user_acceptance" => {
            let lower = entry.summary.trim_start().to_ascii_lowercase();
            let tone = if lower.contains("return") || lower.contains("reject") {
                CORAL
            } else {
                theme::GREEN
            };
            Some(("REVIEW", tone))
        }
        "delegated_consultation" => Some(("CONSULT", TEAL)),
        k if k.starts_with("delegated_") => Some(("WORKCELL", TEAL)),
        _ => None,
    }
}

fn delta_rev_headline(rev: &FileRevision, delta: Option<&DeltaResult>) -> String {
    if let Some(h) = delta
        .map(|d| d.headline.trim())
        .filter(|s| !s.is_empty())
    {
        return h.to_owned();
    }
    if let Some(desc) = non_empty(&rev.description) {
        return clip(desc, 110);
    }
    let badge = rev.rev_badge();
    match rev.byte_delta() {
        Some(bd) if bd > 0 => format!("{badge} · +{}", format_bytes(bd as u64)),
        Some(bd) if bd < 0 => format!("{badge} · -{}", format_bytes(bd.unsigned_abs())),
        _ => badge,
    }
}

fn find_revision_for_artifact<'a>(
    ledger: &'a FileRevisionLedger,
    artifact: &DeliveryArtifact,
) -> Option<&'a FileRevision> {
    let art_ref = artifact.reference.trim();
    if !art_ref.is_empty() {
        if let Some(rev) = ledger
            .revisions
            .iter()
            .rev()
            .find(|r| r.current.reference == art_ref)
        {
            return Some(rev);
        }
        if let Some(digest) = art_ref.strip_prefix("object:") {
            if !digest.is_empty() {
                let art_path = artifact.path.trim().trim_start_matches("./");
                if let Some(rev) = ledger.revisions.iter().rev().find(|r| {
                    r.current.blob_digest == digest
                        && (art_path.is_empty()
                            || r.current.path.trim().trim_start_matches("./") == art_path)
                }) {
                    return Some(rev);
                }
            }
        }
    }
    let art_path = artifact.path.trim();
    if !art_path.is_empty() {
        if let Some(rev) = ledger.path_revisions(art_path).last().copied() {
            return Some(rev);
        }
        let norm = art_path.trim_start_matches("./");
        if let Some(rev) = ledger
            .revisions
            .iter()
            .rev()
            .find(|r| r.current.path.trim().trim_start_matches("./") == norm)
        {
            return Some(rev);
        }
    }
    None
}

fn hairline_divider(ui: &mut Ui) {
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 7.0_f32), Sense::hover());
    let y = rect.center().y;
    ui.painter().line_segment(
        [pos2(rect.left(), y), pos2(rect.right(), y)],
        Stroke::new(0.75_f32, if dark { p.hairline } else { p.border }),
    );
}

fn work_chip(ui: &mut Ui, model: &StageModel, id: &str, focus: &mut Focus) {
    let p = theme::palette(ui);
    if chip(ui, model.work_title(id), p.accent, false)
        .on_hover_text(model.work(id).map_or(id, |w| w.title.as_str()))
        .clicked()
    {
        *focus = Focus::Work(id.to_owned());
    }
}

fn live_dock_action_label(stream: &StreamMonitorState) -> Option<(&'static str, &'static str)> {
    if stream.size == stream::DockSize::Ticker {
        Some((
            "Expand Live Dock ↗",
            "Expand the Always-Live Bottom Dock",
        ))
    } else {
        None
    }
}

fn persona_chip(ui: &mut Ui, view: &View, id: &str, focus: &mut Focus) {
    if chip(ui, view.model.label(id), view.color(id), false).clicked() {
        *focus = Focus::Persona(id.to_owned());
    }
}

fn humanize_token(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed == "claimed_complete" {
        return "Claimed complete".to_owned();
    }
    if trimmed == "follow_through_gap" {
        return "Follow-through gap".to_owned();
    }
    let clean = trimmed.replace('_', " ");
    let mut chars = clean.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
    }
}

fn humanize_tool_name(raw: &str) -> String {
    let t = raw.trim();
    match t {
        "work.outcome" | "outcome.update" | "outcome.create" => "Outcome".to_owned(),
        "work.handoff" | "handoff.offer" | "handoff.accept" => "Handoff".to_owned(),
        "work.deliver" | "delivery.issue" | "delivery.create" => "Deliver".to_owned(),
        "work.review" | "delivery.review" | "delivery.check" => "Review".to_owned(),
        "work.agreement" | "agreement.propose" | "agreement.endorse" => "Agreement".to_owned(),
        "work.request" | "human.request" => "Ask human".to_owned(),
        "peer.message" | "work.message" | "message.send" => "Message".to_owned(),
        "workspace.write" => "Write file".to_owned(),
        "workspace.edit" => "Edit file".to_owned(),
        "workspace.read" | "workspace.open" => "Read file".to_owned(),
        "workspace.bundle" => "Bundle".to_owned(),
        "workspace.list" | "workspace.search" => "Search files".to_owned(),
        "asset.save" | "asset.register" => "Save asset".to_owned(),
        "asset.import" => "Import asset".to_owned(),
        "asset.organize" => "Organize".to_owned(),
        "asset.retire" => "Retire asset".to_owned(),
        "command.run" | "command.local" => "Run command".to_owned(),
        other => {
            let leaf = other.rsplit_once('.').map_or(other, |(_, suffix)| suffix);
            humanize_token(leaf)
        }
    }
}

fn outcome_has_open_gap(o: &OutcomeNode) -> bool {
    matches!(
        o.ownership_state.as_str(),
        "follow_through_gap" | "unowned" | "unclaimed" | "declined" | "disputed"
    ) || (o.state == "claimed_complete" && !o.remaining.is_empty())
}

/// Honest single primary status `(label, tone)` for an outcome so bright green
/// `[Complete]` never renders beside `[Follow-through gap]`.
fn outcome_display_status(o: &OutcomeNode, p: theme::Palette) -> (String, Color32) {
    if outcome_is_withdrawn(o) {
        return ("Withdrawn".to_owned(), p.muted);
    }
    let has_gap = outcome_has_open_gap(o);
    if o.state == "claimed_complete" {
        if has_gap {
            return ("Claimed · gap open".to_owned(), p.amber);
        }
        if o.ownership_state == "waiting_owner" {
            return ("Claimed · waiting".to_owned(), p.amber);
        }
        if o.ownership_state == "ready_owner" {
            return ("Claimed · remaining".to_owned(), TEAL);
        }
        return ("Complete".to_owned(), theme::GREEN);
    }
    let label = humanize_token(&o.state);
    let tone = if has_gap && matches!(o.state.as_str(), "complete" | "completed" | "done" | "met") {
        p.amber
    } else {
        outcome_state_color(&o.state, p)
    };
    (label, tone)
}

fn should_show_ownership_badge(o: &OutcomeNode, primary_label: &str) -> bool {
    let Some(own_state) = non_empty(&o.ownership_state) else {
        return false;
    };
    if outcome_is_withdrawn(o) {
        return false;
    }
    if matches!(own_state, "owned" | "accepted" | "withdrawn") {
        return false;
    }
    if o.state == "claimed_complete"
        && matches!(
            own_state,
            "claimed_complete"
                | "follow_through_gap"
                | "unowned"
                | "unclaimed"
                | "declined"
                | "disputed"
                | "waiting_owner"
                | "ready_owner"
        )
    {
        return false;
    }
    let own_label = humanize_token(own_state);
    if own_label.is_empty()
        || own_label.eq_ignore_ascii_case(primary_label)
        || (primary_label.eq_ignore_ascii_case("completed")
            && own_label.eq_ignore_ascii_case("complete"))
        || (primary_label.eq_ignore_ascii_case("complete")
            && own_label.eq_ignore_ascii_case("completed"))
    {
        return false;
    }
    true
}

fn desc_repeats_title_prefix(raw_short_title: &str, title: &str, desc_excerpt: &str) -> bool {
    if raw_short_title.trim().is_empty() {
        return true;
    }
    let t_norm = document::excerpt(title, 120);
    let t_stem = t_norm
        .trim()
        .trim_end_matches(['…', '.', ':', ';', '—', '–', '-', ' '])
        .trim();
    let d_stem = desc_excerpt
        .trim()
        .trim_end_matches(['…', '.', ':', ';', '—', '–', '-', ' '])
        .trim();
    if t_stem.is_empty() || d_stem.is_empty() {
        return true;
    }
    let t_low = t_stem.to_lowercase();
    let d_low = d_stem.to_lowercase();
    if d_low == t_low || t_low.starts_with(&d_low) {
        return true;
    }
    d_low.starts_with(&t_low) && (t_low.len() >= 12 || d_low.len() <= t_low.len() + 24)
}

fn outcome_state_color(state: &str, p: theme::Palette) -> Color32 {
    match state {
        "complete" | "completed" | "claimed_complete" | "done" | "met" | "verified"
        | "accepted" => theme::GREEN,
        "in_progress" | "active" | "working" | "partial" => TEAL,
        "blocked" | "failed" | "abandoned" | "cancelled" => CORAL,
        "waiting" | "pending" | "open" | "needs_review" => p.amber,
        "withdrawn" => p.muted,
        _ => p.muted,
    }
}

fn ownership_state_color(state: &str, p: theme::Palette) -> Color32 {
    match state {
        "owned" | "accepted" | "claimed" | "claimed_complete" | "committed" => theme::GREEN,
        "ready_owner" => TEAL,
        "waiting_owner" | "pending" | "invited" | "proposed" => p.amber,
        "follow_through_gap" | "unowned" | "unclaimed" | "declined" | "disputed" => CORAL,
        "withdrawn" => p.muted,
        _ => p.muted,
    }
}

fn delivery_verdict(d: &DeliveryNode, p: theme::Palette) -> (&'static str, Color32) {
    match d.accepted {
        Some(true) => ("Accepted", theme::GREEN),
        Some(false) => ("Returned", CORAL),
        None if d.reviewed => ("Reviewed", p.muted),
        None => ("Awaiting review", p.amber),
    }
}

// ---------------------------------------------------------------------------
// Shared cards: delivery, outcome, timeline, inline team composer
// ---------------------------------------------------------------------------

fn delivery_card(
    ui: &mut Ui,
    view: &View,
    reference: &str,
    focus: &mut Focus,
    actions: &mut Actions,
    show_owner: bool,
) {
    let model = view.model;
    let Some(d) = model.delivery(reference) else {
        return;
    };
    let p = theme::palette(ui);
    let (verdict_label, verdict_tone) = delivery_verdict(d, p);
    let selected = *focus == Focus::Delivery(reference.to_owned());
    let card_tone = if d.checks_failed > 0 && d.accepted != Some(true) {
        Some(CORAL)
    } else if d.accepted == Some(true) {
        Some(theme::GREEN)
    } else {
        None
    };

    let resp = clickable_card(ui, ("drawer-delivery", reference), card_tone, selected, |ui| {
        ui.add(egui::Label::new(design::semibold(&d.title, 12.5_f32).color(p.text)).wrap());
        if let Some(su) = non_empty(&d.supported_use) {
            let excerpt = document::excerpt(su, 120);
            if !excerpt.is_empty() {
                ui.add_space(2.0_f32);
                ui.add(
                    egui::Label::new(RichText::new(excerpt).size(11.2_f32).color(p.muted))
                        .wrap(),
                );
            }
        }
        ui.add_space(4.0_f32);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(5.0_f32, 3.0_f32);
            status_pill(ui, verdict_label, verdict_tone, false);
            if d.checks > 0 {
                if d.checks_failed > 0 {
                    status_pill(ui, &format!("! {} failed", d.checks_failed), CORAL, false);
                } else if d.checks_passed > 0 {
                    status_pill(ui, &format!("✓ {} passed", d.checks_passed), theme::GREEN, false);
                } else {
                    status_pill(ui, &count_label(d.checks, "check", "checks"), p.muted, false);
                }
            }
            if let Some(primary) = d.artifacts.get(
                crate::desktop::neural::stage::model::primary_report_artifact_index(&d.artifacts),
            ) {
                let badge = non_empty(primary.badge).unwrap_or("FILE");
                let badge_col =
                    Color32::from_rgb(primary.color[0], primary.color[1], primary.color[2]);
                micro_source_tag(ui, badge, badge_col);
                let fname = non_empty(&primary.name)
                    .or_else(|| non_empty(&primary.path))
                    .unwrap_or(&primary.reference);
                let extra = d.artifacts.len().saturating_sub(1);
                let label = if extra > 0 {
                    format!("{} +{extra}", clip(fname, 26))
                } else {
                    clip(fname, 30)
                };
                ui.label(
                    RichText::new(label)
                        .monospace()
                        .size(10.5_f32)
                        .color(p.muted),
                );
            }
            if show_owner && !d.owner.is_empty() {
                ui.label(
                    RichText::new(model.label(&d.owner))
                        .size(11.0_f32)
                        .color(p.ink_on(
                            view.color(&d.owner),
                            if selected { p.selection } else { p.canvas },
                        )),
                );
            }
        });
    });
    let hover_tip = if let Some(su) = non_empty(&d.supported_use) {
        format!("{}\n{}", d.title, document::excerpt(su, 200))
    } else {
        d.title.clone()
    };
    let resp = resp.on_hover_text(hover_tip);
    if resp.hovered() {
        actions.push(Action::PrefetchDelivery(d.reference.clone()));
    }
    if resp.clicked() {
        *focus = Focus::Delivery(reference.to_owned());
        actions.push(Action::OpenDeliveryReader {
            reference: d.reference.clone(),
            artifact: None,
        });
    }
    ui.add_space(4.0_f32);
}

fn outcome_row(
    ui: &mut Ui,
    view: &View,
    reference: &str,
    focus: &mut Focus,
    show_owner: bool,
    show_desc: bool,
) {
    let model = view.model;
    let Some(o) = model.outcome(reference) else {
        return;
    };
    let p = theme::palette(ui);
    let withdrawn = outcome_is_withdrawn(o);
    let (state_label, tone) = outcome_display_status(o, p);
    let card_tone = (!withdrawn).then_some(tone);
    let selected = *focus == Focus::Outcome(reference.to_owned());
    let title = non_empty(&o.short_title)
        .map(str::to_owned)
        .unwrap_or_else(|| document::excerpt(&o.description, 64));
    let owner = non_empty(&o.owner);

    let resp = clickable_card(ui, ("drawer-outcome", reference), card_tone, selected, |ui| {
        if withdrawn {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0_f32, 3.0_f32);
                mono_badge(ui, "withdrawn", p.muted);
                if show_owner {
                    if let Some(ow) = owner {
                        ui.label(
                            RichText::new(model.label(ow))
                                .size(10.5_f32)
                                .color(p.muted),
                        );
                    }
                }
            });
            ui.add_space(2.0_f32);
            ui.add(
                egui::Label::new(RichText::new(&title).size(11.5_f32).color(p.muted)).wrap(),
            );
            return;
        }
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0_f32, 3.0_f32);
            if !state_label.is_empty() {
                status_pill(ui, &state_label, tone, false);
            }
            if show_owner {
                if let Some(ow) = owner {
                    let ow_col = view.color(ow);
                    status_pill(ui, model.label(ow), ow_col, false);
                }
            }
            if should_show_ownership_badge(o, &state_label) {
                if let Some(own_state) = non_empty(&o.ownership_state) {
                    let own_label = humanize_token(own_state);
                    let ost = ownership_state_color(own_state, p);
                    mono_badge(ui, &own_label, ost);
                }
            }
        });
        ui.add_space(3.0_f32);
        ui.add(egui::Label::new(design::semibold(&title, 12.5_f32).color(p.text)).wrap());
        if show_desc && !o.description.trim().is_empty() {
            let desc_excerpt = document::excerpt(&o.description, 120);
            if !desc_repeats_title_prefix(&o.short_title, &title, &desc_excerpt) {
                ui.add_space(2.0_f32);
                ui.add(
                    egui::Label::new(RichText::new(desc_excerpt).size(11.5_f32).color(p.muted))
                        .wrap(),
                );
            }
        }
    });
    if resp.clicked() {
        *focus = Focus::Outcome(reference.to_owned());
    }
    ui.add_space(4.0_f32);
}

fn timeline_entry_index(model: &StageModel, entry: &Entry) -> Option<usize> {
    model.timeline.binary_search_by_seq(entry.seq).ok()
}

fn is_drawer_human_broadcast_candidate(e: &Entry) -> bool {
    let is_human = e.kind == "user_message"
        || (e.kind == "message" && e.actor.eq_ignore_ascii_case("user"));
    if !is_human || e.target.is_empty() || e.target == "*" || e.target.eq_ignore_ascii_case("user") {
        return false;
    }
    !drawer_broadcast_body(e).is_empty()
}

fn drawer_broadcast_body(e: &Entry) -> &str {
    let full = e.full_text.trim();
    if !full.is_empty() {
        full
    } else {
        e.summary.trim()
    }
}

fn format_drawer_grouped_target(model: &StageModel, work_id: &str, targets: &[String]) -> String {
    let work_members = model.work(work_id).map(|w| w.members.len()).unwrap_or(0);
    if targets.len() >= 3 || (work_members >= 2 && targets.len() >= work_members) {
        format!("Everyone ({})", targets.len())
    } else {
        targets
            .iter()
            .map(|t| model.label(t))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn timeline_list(ui: &mut Ui, view: &View, indices: &[usize], focus: &mut Focus) {
    let p = theme::palette(ui);
    let timeline = &view.model.timeline;
    if indices.is_empty() || !indices.iter().any(|&i| i < timeline.len()) {
        ui.label(RichText::new("Nothing recorded yet.").size(12.0_f32).color(p.muted));
        return;
    }
    // Group identical human broadcast messages sent to multiple personas within 5s
    // into a single `You → Everyone (N)` row instead of N duplicate entries.
    let mut consumed = vec![false; indices.len()];
    let mut groups: Vec<(usize, Vec<String>, Vec<i64>)> = Vec::with_capacity(indices.len());
    for pos in 0..indices.len() {
        if consumed[pos] {
            continue;
        }
        let idx = indices[pos];
        let Some(lead) = timeline.get(idx) else {
            continue;
        };
        consumed[pos] = true;
        let mut grouped_targets: Vec<String> = Vec::new();
        let mut grouped_seqs: Vec<i64> = vec![lead.seq];
        if is_drawer_human_broadcast_candidate(lead) {
            let lead_body = drawer_broadcast_body(lead);
            grouped_targets.push(lead.target.clone());
            for next_pos in (pos + 1)..indices.len() {
                if consumed[next_pos] {
                    continue;
                }
                let Some(cand) = timeline.get(indices[next_pos]) else {
                    continue;
                };
                if !is_drawer_human_broadcast_candidate(cand) {
                    continue;
                }
                if (lead.created - cand.created).abs() <= 5
                    && cand.actor == lead.actor
                    && cand.work == lead.work
                    && drawer_broadcast_body(cand) == lead_body
                    && !grouped_targets.iter().any(|t| t == &cand.target)
                {
                    consumed[next_pos] = true;
                    grouped_targets.push(cand.target.clone());
                    grouped_seqs.push(cand.seq);
                }
            }
        }
        if grouped_targets.len() <= 1 {
            grouped_targets.clear();
        }
        groups.push((idx, grouped_targets, grouped_seqs));
    }
    editorial_card(ui, None, |ui| {
        let mut shown = 0usize;
        for (idx, grouped_targets, grouped_seqs) in &groups {
            let Some(entry) = timeline.get(*idx) else {
                continue;
            };
            if shown > 0 {
                hairline_divider(ui);
            }
            entry_row(ui, view, entry, grouped_targets, grouped_seqs, focus, p);
            shown += 1;
        }
    });
}

fn cached_node_timeline_indices<'a>(
    model: &StageModel,
    state: &'a mut State,
    node: &Node,
    limit: usize,
) -> &'a [usize] {
    let key_focus = match node {
        Node::Persona(id) => Focus::Persona(id.clone()),
        Node::Work(id) => Focus::Work(id.clone()),
        Node::Delivery(r) => Focus::Delivery(r.clone()),
        Node::Outcome(r) => Focus::Outcome(r.clone()),
        Node::User => Focus::None,
    };
    state.cached_timeline(
        model.timeline_generation,
        model.timeline.len(),
        &key_focus,
        limit,
        || {
            let indexed_seqs: Option<&[i64]> = match node {
                Node::Persona(id) => Some(
                    model
                        .recent_by_persona
                        .get(id)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]),
                ),
                Node::Work(id) => Some(
                    model
                        .recent_by_work
                        .get(id)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]),
                ),
                Node::Delivery(r) => Some(
                    model
                        .recent_by_delivery
                        .get(r)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]),
                ),
                Node::Outcome(r) => Some(
                    model
                        .recent_by_outcome
                        .get(r)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]),
                ),
                Node::User => None,
            };
            let raw_cap = limit.saturating_mul(2).max(limit);
            let raw: Vec<usize> = if let Some(seqs) = indexed_seqs {
                seqs.iter()
                    .filter_map(|&seq| model.entry(seq))
                    .filter(|e| !e.is_quiet())
                    .take(raw_cap)
                    .filter_map(|e| timeline_entry_index(model, e))
                    .collect()
            } else {
                model
                    .timeline_for(node)
                    .filter(|e| !e.is_quiet())
                    .take(raw_cap)
                    .filter_map(|e| timeline_entry_index(model, e))
                    .collect()
            };
            dedup_timeline_indices(model, raw, limit)
        },
    )
}

fn timeline_for_node(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    node: &Node,
    focus: &mut Focus,
    limit: usize,
) {
    let indices = cached_node_timeline_indices(view.model, state, node, limit);
    timeline_list(ui, view, indices, focus);
}

fn timeline_section_if_any(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    heading_label: &str,
    node: &Node,
    focus: &mut Focus,
    limit: usize,
) {
    let indices = cached_node_timeline_indices(view.model, state, node, limit);
    let timeline = &view.model.timeline;
    if indices.is_empty() || !indices.iter().any(|&i| i < timeline.len()) {
        return;
    }
    section(ui, heading_label);
    timeline_list(ui, view, indices, focus);
}

fn entry_row(
    ui: &mut Ui,
    view: &View,
    entry: &Entry,
    grouped_targets: &[String],
    grouped_seqs: &[i64],
    focus: &mut Focus,
    p: theme::Palette,
) {
    let selected = match focus {
        Focus::Event(seq) => grouped_seqs.contains(seq),
        _ => false,
    };
    let inner = ui.vertical(|ui| {
        ui.set_width(ui.available_width());
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(5.0_f32, 2.0_f32);
            if entry.created > 0 {
                ui.label(
                    RichText::new(clock(entry.created))
                        .monospace()
                        .size(10.5_f32)
                        .color(p.muted),
                );
            }
            let actor_col = p.ink(view.color(&entry.actor));
            ui.label(design::semibold(view.model.label(&entry.actor), 11.5_f32).color(actor_col));
            if grouped_targets.len() > 1 {
                ui.label(RichText::new("→").size(11.0_f32).color(p.muted));
                let target_lbl =
                    format_drawer_grouped_target(view.model, &entry.work, grouped_targets);
                ui.label(design::semibold(target_lbl, 11.5_f32).color(p.ink(p.accent)));
            } else if !entry.target.is_empty() && entry.target != entry.actor {
                ui.label(RichText::new("→").size(11.0_f32).color(p.muted));
                if entry.target.eq_ignore_ascii_case("user") {
                    ui.label(
                        design::semibold(view.model.label(&entry.target), 11.5_f32)
                            .color(p.ink(p.accent)),
                    );
                } else {
                    let target_col = if view.model.persona(&entry.target).is_some() {
                        p.ink(view.color(&entry.target))
                    } else {
                        p.muted
                    };
                    ui.label(
                        RichText::new(view.model.label(&entry.target))
                            .size(11.5_f32)
                            .color(target_col),
                    );
                }
            }
            if let Some((tag, tone)) = entry_semantic_micro_tag(entry, p) {
                micro_source_tag(ui, tag, tone);
            }
        });
        let formatted_summary = format_timeline_entry_summary(entry);
        let summary_excerpt = document::excerpt(&formatted_summary, 180);
        ui.add(
            egui::Label::new(
                RichText::new(summary_excerpt)
                    .size(12.0_f32)
                    .color(if selected { p.text } else { p.muted }),
            )
            .wrap(),
        );
    });
    let rect = inner.response.rect.expand2(vec2(3.0_f32, 2.0_f32));
    let mut resp = ui
        .interact(rect, ui.make_persistent_id(("drawer-entry", entry.seq)), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if grouped_targets.len() > 1 {
        let names = grouped_targets
            .iter()
            .map(|t| view.model.label(t))
            .collect::<Vec<_>>()
            .join(", ");
        resp = resp.on_hover_text(format!("Broadcast to {}: {names}", grouped_targets.len()));
    }
    if selected || resp.hovered() {
        ui.painter().rect_stroke(
            rect,
            5,
            Stroke::new(0.85_f32, if selected { p.accent } else { p.border }),
            egui::StrokeKind::Inside,
        );
    }
    if resp.clicked() {
        *focus = Focus::Event(entry.seq);
    }
}

// ---------------------------------------------------------------------------
// 6. Focus::Event(seq) — Full Event / Message Reader
// ---------------------------------------------------------------------------

fn event(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    seq: i64,
    focus: &mut Focus,
    actions: &mut Actions,
) {
    let model = view.model;
    let Some(e) = model.entry(seq) else {
        heading(ui, "Event", None, None, &format!("#{seq}"), focus, actions, true);
        ui.weak("Event not found in timeline.");
        return;
    };
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let flow_relay = view.flow.relay_by_seq(seq);

    let kind_label = humanize_token(&e.kind);
    let eyebrow = if kind_label.is_empty() {
        format!("Event #{seq}")
    } else {
        format!("Event #{seq} · {kind_label}")
    };
    let title = match (non_empty(model.label(&e.actor)), e.created > 0) {
        (Some(actor), true) => format!("{actor} at {} UTC", clock(e.created)),
        (Some(actor), false) => actor.to_owned(),
        (None, true) => format!("{} UTC", clock(e.created)),
        (None, false) => format!("Event #{seq}"),
    };
    heading(
        ui,
        &eyebrow,
        None,
        None,
        &title,
        focus,
        actions,
        true,
    );
    hairline_divider(ui);

    drawer_scroll_body(ui, ("stage-drawer-event", seq), 4, 24, |ui| {
    // Actor → Target and Work chips
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(5.0_f32, 4.0_f32);
        if model.persona(&e.actor).is_some() {
            persona_chip(ui, view, &e.actor, focus);
        } else {
            status_pill(ui, model.label(&e.actor), p.muted, false);
        }
        if !e.target.is_empty() && e.target != e.actor {
            ui.label(RichText::new("→").size(12.0_f32).color(p.muted));
            if model.persona(&e.target).is_some() {
                persona_chip(ui, view, &e.target, focus);
            } else if e.target.eq_ignore_ascii_case("user") {
                status_pill(ui, model.label(&e.target), p.accent, false);
            } else {
                status_pill(ui, model.label(&e.target), p.muted, false);
            }
        }
        if !e.work.is_empty() {
            work_chip(ui, model, &e.work, focus);
        }
    });

    if e.kind == "decision_rejected" {
        ui.add_space(6.0_f32);
        let rej_seq = e.seq;
        if compact_action_button(ui, "Inspect rejected response", CORAL, true)
            .on_hover_ui(|ui| {
                ui.label(format!(
                    "Inspect the rejected model response for event #{rej_seq}"
                ));
            })
            .clicked()
        {
            actions.push(Action::OpenRejection(rej_seq));
        }
    }

    let body = non_empty(&e.full_text).unwrap_or(&e.summary);

    if let Some(relay) = flow_relay {
        if let Some(cmd) = relay.command.as_deref() {
            // Structured command terminal card (real stdout/stderr + ↻ Next turn + Flow/Bench links)
            ui.add_space(12.0_f32);
            egui::Sides::new()
                .height(22.0_f32)
                .spacing(6.0_f32)
                .shrink_left()
                .show(
                    ui,
                    |ui| {
                        design::quiet_section_label(ui, "Command execution");
                    },
                    |ui| {
                        if delta_pill_button(ui, "Inspect in Flow ↗", p.blue, true, true)
                            .on_hover_text("Inspect this command run in Flow & Outputs")
                            .clicked()
                        {
                            actions.push(Action::InspectFlowRelay {
                                relay_id: relay.id,
                                expand: true,
                            });
                        }
                    },
                );
            ui.add_space(4.0_f32);
            let scope = format!("event-{seq}");
            let _ = persona::paint_command_terminal_card(
                ui,
                view,
                state,
                &scope,
                cmd,
                None,
                actions,
                p,
                dark,
            );

            if !body.trim().is_empty() && body.trim() != cmd.command_line.trim() {
                ui.add_space(8.0_f32);
                egui::CollapsingHeader::new(
                    RichText::new("Raw event record")
                        .monospace()
                        .size(10.0_f32)
                        .color(p.muted),
                )
                .id_salt(("event-raw-cmd", seq))
                .default_open(false)
                .show(ui, |ui| {
                    paint_tool_or_raw_body(ui, body, p);
                });
            }
        } else {
            // Peer handoff / message / file handoff / delivery / review direction strip + Inspect in Flow ↗
            let from_label = if relay.from_is_operator || relay.from_actor.eq_ignore_ascii_case("user") {
                "You"
            } else {
                model.label(&relay.from_actor)
            };
            let (to_badge, to_tone) = persona::relay_target_badge(&relay.to, view, p);
            let dir_text = format!("{} {to_badge}", clip(from_label, 14));
            let (kind_lbl, kind_tone) = persona::relay_kind_badge(relay, p);

            ui.add_space(10.0_f32);
            editorial_card(ui, Some(if relay.problem { CORAL } else { to_tone }), |ui| {
                ui.spacing_mut().item_spacing.y = 5.0_f32;
                egui::Sides::new()
                    .height(20.0_f32)
                    .spacing(6.0_f32)
                    .shrink_left()
                    .show(
                        ui,
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                            persona::mini_mono_pill(ui, &dir_text, to_tone, 17.0_f32);
                            persona::mini_mono_pill(ui, &kind_lbl, kind_tone, 17.0_f32);
                            if let Some(verdict) = relay.verdict.as_deref().and_then(non_empty) {
                                let vt = if relay.problem { CORAL } else { theme::GREEN };
                                persona::mini_mono_pill(ui, &clip(verdict, 18), vt, 17.0_f32);
                            }
                        },
                        |ui| {
                            if delta_pill_button(ui, "Inspect in Flow ↗", p.blue, true, true)
                                .on_hover_text("Inspect this relay in Flow & Outputs")
                                .clicked()
                            {
                                actions.push(Action::InspectFlowRelay {
                                    relay_id: relay.id,
                                    expand: false,
                                });
                            }
                        },
                    );
                if !relay.file_paths.is_empty() {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(4.0_f32, 3.0_f32);
                        for path in relay.file_paths.iter().take(6) {
                            let leaf = short_path_leaf(path);
                            persona::mini_mono_pill(ui, &clip(leaf, 28), p.amber, 16.0_f32)
                                .on_hover_text(path.as_str());
                        }
                        if relay.file_paths.len() > 6 {
                            let extra = relay.file_paths.len().saturating_sub(6);
                            ui.label(
                                RichText::new(format!("+{extra} more"))
                                    .monospace()
                                    .size(9.5_f32)
                                    .color(p.muted),
                            );
                        }
                    });
                }
            });

            // Full untruncated message / event body
            let display_body = relay
                .full_body
                .as_deref()
                .and_then(non_empty)
                .filter(|fb| fb.len() > body.len())
                .unwrap_or(body);
            section(ui, "Full text");
            if e.kind_group == EntryKind::Tool {
                paint_tool_or_raw_body(ui, display_body, p);
            } else {
                editorial_card(ui, None, |ui| {
                    drawer_markdown(ui, display_body);
                });
            }
        }
    } else {
        // Full untruncated message / event body
        section(ui, "Full text");
        if e.kind_group == EntryKind::Tool {
            paint_tool_or_raw_body(ui, body, p);
        } else {
            let is_diag_event = matches!(
                e.kind.as_str(),
                "runner_failure" | "provider_failure" | "control_changed"
            );
            let accent = (e.kind == "decision_rejected"
                || matches!(e.kind.as_str(), "runner_failure" | "provider_failure"))
            .then_some(CORAL);
            if is_diag_event {
                let (clean, had_noise) = sanitize_diagnostic_text(body);
                editorial_card(ui, accent, |ui| {
                    ui.add(
                        egui::Label::new(RichText::new(&clean).size(12.5_f32).color(p.text))
                            .wrap()
                            .selectable(true),
                    );
                });
                if had_noise {
                    ui.add_space(6.0_f32);
                    egui::CollapsingHeader::new(
                        RichText::new("Raw diagnostics")
                            .monospace()
                            .size(10.0_f32)
                            .color(p.muted),
                    )
                    .id_salt(("event-raw-diag", seq))
                    .default_open(false)
                    .show(ui, |ui| {
                        paint_tool_or_raw_body(ui, body, p);
                    });
                }
            } else {
                editorial_card(ui, accent, |ui| {
                    drawer_markdown(ui, body);
                });
            }
        }
    }

    // Direct file open card when this event wrote, edited, or registered a file
    if let Some(fref) = e.file_reference.as_deref().and_then(non_empty) {
        let display_path = e
            .file_path
            .as_deref()
            .and_then(non_empty)
            .unwrap_or(fref);
        let fmt = crate::desktop::renderers::probe_path(display_path, None);
        section(ui, "File");
        let resp = clickable_card(ui, ("event-file", seq, fref), Some(fmt.color), false, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                micro_source_tag(ui, fmt.tag, fmt.color);
                ui.add(
                    egui::Label::new(
                        design::semibold(short_path_leaf(display_path), 12.2_f32).color(p.text),
                    )
                    .truncate()
                    .selectable(false),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(
                        RichText::new("Open ↗")
                            .monospace()
                            .size(10.0_f32)
                            .color(p.ink(TEAL)),
                    );
                });
            });
        });
        if resp
            .on_hover_text(format!("{display_path}\nClick to open in file viewer"))
            .clicked()
        {
            actions.push(Action::OpenResource(fref.to_owned()));
        }
    }

    // Linked delivery / outcome cards
    let has_links = e
        .links
        .iter()
        .any(|l| matches!(l, Node::Delivery(_) | Node::Outcome(_)));
    if has_links {
        section(ui, "Linked");
        for link in &e.links {
            match link {
                Node::Delivery(r) => delivery_card(ui, view, r, focus, actions, true),
                Node::Outcome(r) => outcome_row(ui, view, r, focus, true, false),
                _ => {}
            }
        }
    }

    // Quick navigation link (actor/target chips are already clickable at top)
    if !e.work.is_empty() {
        ui.add_space(8.0_f32);
        if secondary_link(ui, "Activity board ↗").clicked() {
            actions.push(Action::OpenTool(Tool::Activity));
        }
    }
    });
}

fn paint_tool_or_raw_body(ui: &mut Ui, body: &str, p: theme::Palette) {
    let trimmed = body.trim();
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        document::code(ui, trimmed, "json");
        return;
    }
    egui::Frame::new()
        .fill(p.field)
        .stroke(Stroke::new(0.75_f32, p.hairline))
        .corner_radius(6)
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(
                egui::Label::new(
                    RichText::new(body)
                        .monospace()
                        .size(11.2_f32)
                        .color(p.text),
                )
                .wrap()
                .selectable(true),
            );
        });
}

// ---------------------------------------------------------------------------
// 7. Focus::Request(ref) — Direct Human Request Responder
// ---------------------------------------------------------------------------

fn request(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    reference: &str,
    focus: &mut Focus,
    actions: &mut Actions,
) {
    let model = view.model;
    let Some(n) = model.need(reference) else {
        heading(
            ui,
            "Needs you · Request",
            Some(theme::palette(ui).amber),
            None,
            reference,
            focus,
            actions,
            true,
        );
        ui.weak("This request is no longer open.");
        return;
    };
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);

    // Reset transient reply draft & disposition only when switching to a different request ID
    // (preserve draft across same-request revision advances like `Take request` @1 -> @2).
    let base_req_id = reference
        .rsplit_once('@')
        .map_or(reference, |(id, _)| id);
    if state.request_ref != base_req_id {
        state.request_ref = base_req_id.to_owned();
        state.request_reply.clear();
        state.request_disposition = RequestDisposition::Observation;
    }

    let req_state_raw = n
        .request_state
        .as_deref()
        .and_then(non_empty)
        .unwrap_or("open");
    let claimed_by = n.claimed_by.as_deref().and_then(non_empty);
    let is_claimed = claimed_by.is_some()
        || req_state_raw.eq_ignore_ascii_case("in_progress")
        || req_state_raw.eq_ignore_ascii_case("claimed");
    let state_label = if req_state_raw.eq_ignore_ascii_case("in_progress") {
        "In progress".to_owned()
    } else {
        humanize_token(req_state_raw)
    };
    let state_tone = if is_claimed { TEAL } else { p.amber };

    heading(
        ui,
        "Needs you · Request",
        Some(p.amber),
        n.request_revision.filter(|&r| r > 0).map(|r| format!("v{r}")).as_deref(),
        &n.title,
        focus,
        actions,
        true,
    );
    hairline_divider(ui);

    // Bottom-pinned Human Action Boundary composer BEFORE `drawer_scroll_body` so the reply
    // editor never jumps or scrolls off-screen when request details change height.
    let avail_before_composer = ui.available_rect_before_wrap();
    let composer_panel =
        egui::TopBottomPanel::bottom(egui::Id::new(("drawer-request-composer", reference)))
            .resizable(false)
            .default_height(148.0_f32)
            .show_separator_line(false)
            .frame(egui::Frame::new().fill(p.panel).inner_margin(egui::Margin {
                left: 0,
                right: 0,
                top: 6,
                bottom: 2,
            }))
            .show_inside(ui, |ui| {
                let composer_w = ui
                    .available_width()
                    .min(ui.clip_rect().width())
                    .max(80.0_f32);
                ui.set_width(composer_w);
                ui.set_max_width(composer_w);
                hairline_divider(ui);
                section(ui, "Human action");
                editorial_card(ui, Some(p.amber), |ui| {
                    // Explicit Human Action Boundary: Take request when unclaimed + explicit
                    // disposition pills (`Observation` | `Complete` | `Unable`) so we NEVER
                    // silently guess Complete vs Contribute.
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(5.0_f32, 4.0_f32);
                        if !is_claimed {
                            if compact_action_button(ui, "Take request", TEAL, !view.busy)
                                .on_hover_text(
                                    "Claim responsibility for this outside step so teammates know you hold it",
                                )
                                .clicked()
                            {
                                let note = state.request_reply.trim().to_owned();
                                actions.push(Action::RespondRequest {
                                    request: reference.to_owned(),
                                    response: ai_personas::neural::human_requests::Response::Take,
                                    note,
                                });
                                state.request_reply.clear();
                            }
                        }
                        for disp in RequestDisposition::ALL {
                            let active = state.request_disposition == disp;
                            let tone = match disp {
                                RequestDisposition::Observation => p.accent,
                                RequestDisposition::Complete => theme::GREEN,
                                RequestDisposition::Unable => CORAL,
                            };
                            let fill = if active {
                                dual_wash(p, dark, tone)
                            } else {
                                p.field
                            };
                            let ink = if active {
                                p.ink_on(tone, fill)
                            } else {
                                p.muted
                            };
                            let border = if active {
                                dual_border(p, dark, tone)
                            } else if dark {
                                p.hairline
                            } else {
                                p.border
                            };
                            let btn = egui::Button::new(if active {
                                design::semibold(disp.label(), 10.8_f32).color(ink)
                            } else {
                                design::medium(disp.label(), 10.8_f32).color(ink)
                            })
                            .fill(fill)
                            .stroke(Stroke::new(if active { 1.0_f32 } else { 0.75_f32 }, border))
                            .corner_radius(egui::CornerRadius::same(10))
                            .min_size(vec2(0.0_f32, 21.0_f32));
                            if ui
                                .add(btn)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                state.request_disposition = disp;
                            }
                        }
                    });
                    ui.add_space(6.0_f32);

                    let edit_id = ui.make_persistent_id(("request-reply", reference));
                    let has_focus = ui.memory(|m| m.has_focus(edit_id));
                    let shortcut =
                        egui::KeyboardShortcut::new(egui::Modifiers::COMMAND, egui::Key::Enter);
                    let shortcut_send =
                        has_focus && ui.input_mut(|i| i.consume_shortcut(&shortcut));

                    ui.add(
                        egui::TextEdit::multiline(&mut state.request_reply)
                            .id(edit_id)
                            .desired_rows(2)
                            .desired_width(f32::INFINITY)
                            .margin(egui::Margin::symmetric(8, 6))
                            .hint_text(state.request_disposition.hint()),
                    );
                    ui.add_space(6.0_f32);

                    let can_send = !view.busy && !state.request_reply.trim().is_empty();
                    let mut do_send = shortcut_send && can_send;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(8.0_f32, 4.0_f32);
                        if ui
                            .add_enabled_ui(can_send, |ui| {
                                theme::primary_btn(ui, state.request_disposition.cta_label())
                            })
                            .inner
                            .clicked()
                        {
                            do_send = true;
                        }
                        ui.label(
                            RichText::new(format!(
                                "{} to send",
                                ui.ctx().format_shortcut(&shortcut)
                            ))
                            .monospace()
                            .size(10.0_f32)
                            .color(p.muted),
                        );
                        if secondary_link(ui, "Full request options ↗").clicked() {
                            actions.push(Action::OpenTool(Tool::Inbox));
                        }
                    });

                    if do_send {
                        let note = state.request_reply.trim().to_owned();
                        actions.push(Action::RespondRequest {
                            request: reference.to_owned(),
                            response: state.request_disposition.response(),
                            note,
                        });
                        state.request_reply.clear();
                    }
                });
            });
    request_bottom_panel_convergence(
        ui.ctx(),
        egui::Id::new("drawer-request-composer-conv"),
        composer_panel.response.rect,
        avail_before_composer,
    );

    drawer_scroll_body(ui, ("stage-drawer-request", reference), 4, 24, |ui| {
        // Requester sigil & identity + Work chip + State / Holder / Revision pills
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(5.0_f32, 4.0_f32);
            if let Some(pid) = &n.persona {
                if model.persona(pid).is_some() {
                    let (sig_r, _) =
                        ui.allocate_exact_size(vec2(18.0_f32, 18.0_f32), Sense::hover());
                    view.paint_sigil(ui, sig_r, pid);
                    persona_chip(ui, view, pid, focus);
                }
            }
            if let Some(wid) = &n.work {
                work_chip(ui, model, wid, focus);
            }
            status_pill(ui, &state_label, state_tone, false);
            if let Some(holder) = claimed_by {
                mono_badge(ui, &format!("Taken by {holder}"), TEAL);
            } else {
                mono_badge(ui, "Unclaimed", p.amber);
            }
        });

        let instructions = n
            .action_instructions
            .as_deref()
            .and_then(non_empty)
            .or_else(|| non_empty(&n.detail));
        if let Some(body) = instructions {
            section(ui, "What is needed");
            editorial_card(ui, Some(p.amber), |ui| {
                drawer_markdown(ui, body);
            });
        }

        if let Some(ret) = n.return_requested.as_deref().and_then(non_empty) {
            section(ui, "Return requested");
            editorial_card(ui, Some(TEAL), |ui| {
                drawer_markdown(ui, ret);
            });
        }

        if !n.request_artifacts.is_empty() {
            section_with_meta(
                ui,
                &format!("Pinned files ({})", n.request_artifacts.len()),
                None,
            );
            editorial_card(ui, None, |ui| {
                for (idx, art) in n.request_artifacts.iter().enumerate() {
                    if idx > 0 {
                        hairline_divider(ui);
                    }
                    let probe_target = non_empty(&art.path)
                        .or_else(|| non_empty(&art.name))
                        .unwrap_or(&art.reference);
                    let pres = crate::desktop::renderers::probe_path(
                        probe_target,
                        non_empty(&art.media),
                    );
                    let badge_txt = if pres.tag != "FILE" {
                        pres.tag
                    } else {
                        non_empty(art.badge).unwrap_or(pres.tag)
                    };
                    let badge_col = if pres.tag == "PDF" {
                        theme::GREEN
                    } else if pres.tag != "FILE" {
                        pres.color
                    } else {
                        Color32::from_rgb(art.color[0], art.color[1], art.color[2])
                    };
                    let display_name = non_empty(&art.name)
                        .or_else(|| non_empty(&art.path).map(short_path_leaf))
                        .unwrap_or(&art.reference);
                    let size_meta = art.size.map(format_bytes);

                    let row_resp = ui
                        .scope(|ui| {
                            egui::Sides::new()
                                .shrink_left()
                                .spacing(8.0_f32)
                                .show(
                                    ui,
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                                        mono_badge(ui, badge_txt, badge_col);
                                        ui.add(
                                            egui::Label::new(
                                                design::semibold(display_name, 12.0_f32)
                                                    .color(p.text),
                                            )
                                            .truncate()
                                            .selectable(false),
                                        );
                                    },
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                                        if let Some(sz) = size_meta {
                                            ui.label(
                                                RichText::new(sz)
                                                    .monospace()
                                                    .size(10.0_f32)
                                                    .color(p.muted),
                                            );
                                        }
                                        ui.label(
                                            RichText::new("Open ↗")
                                                .size(10.5_f32)
                                                .color(p.ink(p.accent)),
                                        );
                                    },
                                );
                        })
                        .response;
                    let hit = ui
                        .interact(
                            row_resp.rect.expand2(vec2(3.0_f32, 2.0_f32)),
                            ui.make_persistent_id(("request-pinned-file", reference, &art.reference)),
                            Sense::click(),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(probe_target);
                    if hit.hovered() {
                        ui.painter().rect_stroke(
                            hit.rect,
                            5,
                            Stroke::new(0.85_f32, p.border_for(badge_col)),
                            egui::StrokeKind::Inside,
                        );
                    }
                    if hit.clicked() {
                        actions.push(Action::OpenResource(art.reference.clone()));
                    }
                }
            });
        }

        if let Some(dref) = n.linked_delivery.as_deref().and_then(non_empty) {
            if model.delivery(dref).is_some() {
                section(ui, "Linked delivery");
                delivery_card(ui, view, dref, focus, actions, true);
            }
        }
    });
}
