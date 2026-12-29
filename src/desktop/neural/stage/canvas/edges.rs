//! Stage Canvas Bézier graph edge renderer: self-iteration loops, peer arcs,
//! persona-work, work-delivery & Evening Tea room-exchange strands, and machined
//! burnished-brass terminal sockets.
use super::super::super::{widgets, TEAL};
use super::super::{
    model::{clip, NowState, PersonaNow, StageModel},
    Action, Actions, Focus, View,
};
use super::{persona_card::format_handoff_tooltip, tooltips_allowed, LayoutMetrics, LitSet};
use crate::desktop::{
    design,
    flow::{HottestHandoff, RelayTarget},
    neural::geom::{cubic_bezier_point, cubic_bezier_tangent, sample_bezier_into},
    theme,
};
use ai_personas::neural::live::LivePreviewKind;
use eframe::egui::{
    self, pos2, vec2, Align2, Color32, CornerRadius, CursorIcon, FontId, Pos2, Rect, Sense, Shape,
    Stroke, StrokeKind, TextStyle, TextWrapMode, Ui, WidgetText,
};
use std::{
    cell::RefCell,
    collections::{hash_map::DefaultHasher, BTreeMap, BTreeSet, HashMap, HashSet},
    hash::{Hash, Hasher},
    path::PathBuf,
    sync::Arc,
};

const PEER_PILL_MIN_DY: f32 = 20.0_f32;
const MAX_LUMINOUS_PEER_ARCS: usize = 2;
const PEER_GUTTER_LEFT_PAD: f32 = 10.0_f32;
const PEER_GUTTER_CARD_PAD: f32 = 10.0_f32;
const SLIM_RAIL_MIN_GUTTER_FOR_PILLS: f32 = 54.0_f32;
const PEER_DOT_R: f32 = 2.0_f32;
const PEER_DOT_DIAM: f32 = 4.0_f32;
const PEER_PILL_CACHE_LIMIT: usize = 128;

#[derive(Hash, PartialEq, Eq)]
struct PeerPillCacheKey {
    first_init: char,
    second_init: char,
    directional: bool,
    is_live: bool,
    count_label: String,
    max_w_px: i32,
    dark: bool,
    galley_epoch: u64,
}

struct PeerClashCache {
    root: PathBuf,
    records_generation: u64,
    flow_generation: u64,
    /// Normalized `(min_id -> (max_id -> has_clash))` so cache hits allocate zero Strings.
    pairs: HashMap<String, HashMap<String, bool>>,
}

thread_local! {
    static PEER_PILL_CACHE: RefCell<HashMap<PeerPillCacheKey, DualDotPill>> =
        RefCell::new(HashMap::new());
    static PEER_CLASH_CACHE: RefCell<Option<PeerClashCache>> = const { RefCell::new(None) };
}

struct LivePeerIntent<'a> {
    from: &'a str,
    to: &'a str,
    work_id: Option<&'a str>,
    snippet: Option<&'a str>,
}

struct LeftGutterWidthCache {
    root: PathBuf,
    records_generation: u64,
    timeline_generation: u64,
    flow_generation: u64,
    scope_work: Option<String>,
    dark: bool,
    galley_epoch: u64,
    scoped_len: usize,
    scoped_fingerprint: u64,
    active_peer_intent_count: usize,
    gutter_w: f32,
}

/// Zero-allocation detector for a single live persona's in-flight peer intent.
fn live_peer_intent_target<'a, F: Fn(&str) -> bool>(
    view: &View<'a>,
    person: &'a PersonaNow,
    scoped_personas: &[&'a PersonaNow],
    is_visible: &F,
) -> Option<LivePeerIntent<'a>> {
    if !person.state.is_live() {
        return None;
    }
    // Top-level `live_reply` takes precedence over preserved `live_peer_target` /
    // `live_peer_text` (see `provider.rs::withdraw_live_preview_for_reply`); do NOT emit
    // a stale live peer comet once a persona has transitioned from `peer.message` → `reply`.
    if person
        .live_reply
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
    {
        return None;
    }
    let model = view.model;
    let pid = person.id.as_str();
    let non_empty = |opt: &'a Option<String>| {
        opt.as_deref().map(str::trim).filter(|s| !s.is_empty())
    };
    let snippet = non_empty(&person.live_peer_text)
        .or_else(|| non_empty(&person.live_draft))
        .or_else(|| non_empty(&person.draft));
    let work_hint = view.scope_work.or(person.work.as_deref());
    let mut matched_to: Option<&'a str> = None;

    // 0. Typed `live_peer_target` channel from in-flight peer message / invitation
    if let Some(target) = person
        .live_peer_target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("user") && *s != "*")
    {
        if let Some(&peer) = scoped_personas.iter().find(|other| {
            other.id.as_str() != pid
                && is_visible(other.id.as_str())
                && (other.id.eq_ignore_ascii_case(target)
                    || other.label.eq_ignore_ascii_case(target))
        }) {
            matched_to = Some(peer.id.as_str());
        }
    }

    // 1. Explicit peer message / reply tool target matching a visible peer
    if matched_to.is_none() {
        if let Some(target) = person
            .tool_target
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let tool_is_peer = person.tool.as_deref().is_some_and(|t| {
                let tl = t.to_ascii_lowercase();
                tl.contains("message") || tl.contains("peer") || tl.contains("reply")
            });
            if tool_is_peer {
                if let Some(&peer) = scoped_personas.iter().find(|other| {
                    other.id.as_str() != pid
                        && is_visible(other.id.as_str())
                        && (other.id.eq_ignore_ascii_case(target)
                            || other.label.eq_ignore_ascii_case(target))
                }) {
                    matched_to = Some(peer.id.as_str());
                }
            }
        }
    }

    // 2. Present-tense `doing` explicitly addressing a visible peer (`→ Name` / `to Name`)
    if matched_to.is_none() {
        let doing_trimmed = person.doing.trim();
        if !doing_trimmed.is_empty() {
            let doing_lower = doing_trimmed.to_ascii_lowercase();
            let looks_peer_directed = doing_trimmed.contains('→')
                || doing_lower.contains("message to ")
                || doing_lower.contains("replying to ")
                || doing_lower.contains("messaging ")
                || doing_lower.contains("asking ");
            if looks_peer_directed {
                if let Some(&peer) = scoped_personas.iter().find(|other| {
                    other.id.as_str() != pid
                        && is_visible(other.id.as_str())
                        && !other.label.trim().is_empty()
                        && doing_lower.contains(&other.label.trim().to_ascii_lowercase())
                }) {
                    matched_to = Some(peer.id.as_str());
                }
            }
        }
    }

    // 3. Streaming/composing response inside a 2-member visible social room -> the other member is the peer
    if matched_to.is_none()
        && (matches!(
            person.active_phase_detail.as_deref(),
            Some("Streaming response" | "Composing" | "To Peer")
        ) || person.live_kind == Some(LivePreviewKind::PeerMessage))
    {
        if let Some(wid) = work_hint {
            if let Some(work) = model.work(wid).filter(|w| w.is_social()) {
                let mut other_iter = work
                    .members
                    .iter()
                    .map(String::as_str)
                    .filter(|&m| m != pid && is_visible(m));
                if let (Some(only_other), None) = (other_iter.next(), other_iter.next()) {
                    matched_to = Some(only_other);
                }
            }
        }
    }

    matched_to.map(|to_id| LivePeerIntent {
        from: pid,
        to: to_id,
        work_id: work_hint,
        snippet,
    })
}

/// Detect ALL live in-flight peer communication intents directly from active `PersonaNow`
/// telemetry so every interacting pair lights up immediately with simultaneous comets.
fn detect_live_peer_intents<'a, F: Fn(&str) -> bool>(
    view: &View<'a>,
    scoped_personas: &[&'a PersonaNow],
    is_visible: F,
) -> Vec<LivePeerIntent<'a>> {
    let mut out: Vec<LivePeerIntent<'a>> = Vec::new();
    for &person in scoped_personas {
        if let Some(intent) = live_peer_intent_target(view, person, scoped_personas, &is_visible) {
            if !out.iter().any(|x| x.from == intent.from && x.to == intent.to) {
                out.push(intent);
            }
        }
    }
    out
}

/// Compute the left gutter width needed before Column 1 so peer collaboration arcs
/// and their dual-dot apex pills (`●A ↔ ●B · N`, `●A → ●B · N`) sit cleanly between
/// `canvas_rect.left() + 10.0` and `col1.left() - 6.0` with zero clipping or card overlap.
pub(super) fn required_left_gutter_width(
    ui: &Ui,
    view: &View,
    scoped_personas: &[&PersonaNow],
) -> f32 {
    if scoped_personas.is_empty() {
        return 12.0_f32;
    }
    let is_visible = |id: &str| scoped_personas.iter().any(|p| p.id.as_str() == id);
    let active_peer_intent_count = if scoped_personas.len() >= 2 {
        scoped_personas
            .iter()
            .filter(|&&person| {
                live_peer_intent_target(view, person, scoped_personas, &is_visible).is_some()
            })
            .count()
    } else {
        0
    };

    let records_generation = view.model.records_generation;
    let timeline_generation = view.model.timeline_generation;
    let flow_generation = view.flow.generation;
    let scope_work = view.scope_work;
    let dark = ui.visuals().dark_mode;
    let galley_epoch = theme::galley_epoch(ui.ctx());
    let scoped_len = scoped_personas.len();
    let scoped_fingerprint = {
        let mut hasher = DefaultHasher::new();
        for &p in scoped_personas {
            p.id.hash(&mut hasher);
            p.work.as_deref().hash(&mut hasher);
        }
        hasher.finish()
    };
    let cache_id = ui.id().with("stage-canvas-left-gutter-width");
    if let Some(cached) = ui.ctx().data(|d| {
        d.get_temp::<Arc<LeftGutterWidthCache>>(cache_id)
            .filter(|c| {
                c.root.as_path() == view.root
                    && c.records_generation == records_generation
                    && c.timeline_generation == timeline_generation
                    && c.flow_generation == flow_generation
                    && c.scope_work.as_deref() == scope_work
                    && c.dark == dark
                    && c.galley_epoch == galley_epoch
                    && c.scoped_len == scoped_len
                    && c.scoped_fingerprint == scoped_fingerprint
                    && c.active_peer_intent_count == active_peer_intent_count
            })
    }) {
        return cached.gutter_w;
    }

    let mut has_peer_arc = false;
    let mut has_live_intent = false;
    let mut max_count: u32 = 0;

    if scoped_personas.len() >= 2 {
        for &person in scoped_personas {
            for link in &person.peers {
                if link.count > 0
                    && link.peer.as_str() != person.id.as_str()
                    && is_visible(link.peer.as_str())
                {
                    has_peer_arc = true;
                    if link.count > max_count {
                        max_count = link.count;
                    }
                }
            }
        }
        if let Some(h) = view.flow.hottest_peer_handoff_for(scope_work) {
            if h.from != h.to && is_visible(h.from.as_str()) && is_visible(h.to.as_str()) {
                has_peer_arc = true;
                if max_count == 0 {
                    max_count = 1;
                }
            }
        }
        if active_peer_intent_count > 0 {
            has_peer_arc = true;
            has_live_intent = true;
            if max_count == 0 {
                max_count = 1;
            }
        }
    }

    let gutter_w = if has_peer_arc {
        // Measure spacious dual-dot pill: `[4px dot] W ↔ [4px dot] W · N`
        // (or `[ring dot] W → [4px dot] W · N·live` when live peer intent exists).
        let sample_l = "W ↔ ";
        let sample_r = if has_live_intent {
            if max_count <= 1 {
                "W · live".to_owned()
            } else {
                format!("W · {}·live", max_count)
            }
        } else {
            format!("W · {}", max_count.max(1))
        };
        let wl = WidgetText::from(design::mono_bold(sample_l, 8.8_f32))
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small)
            .size()
            .x
            .ceil();
        let wr = WidgetText::from(design::mono_bold(&sample_r, 8.8_f32))
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small)
            .size()
            .x
            .ceil();
        // 2 × (4px dot + 2.5px gap) + live ring clearance + 11px interior pad + left/right clearance
        let live_ring_pad = if has_live_intent { 2.0_f32 } else { 0.0_f32 };
        let max_pill_w_needed =
            wl + wr + (PEER_DOT_DIAM + 2.5_f32) * 2.0_f32 + live_ring_pad + 11.0_f32;
        let max_gutter = if has_live_intent { 116.0_f32 } else { 110.0_f32 };
        (PEER_GUTTER_LEFT_PAD + max_pill_w_needed + 13.0_f32).clamp(86.0_f32, max_gutter)
    } else {
        let has_self_loop = scoped_personas.iter().any(|person| {
            let eff_work = scope_work.or(person.work.as_deref());
            view.flow.persona_for_scope(&person.id, eff_work).is_some_and(|fp| {
                fp.self_iteration_streak >= 2
                    || fp
                        .last_passed_to
                        .as_ref()
                        .is_some_and(|t| matches!(t, RelayTarget::SelfLoop { .. }))
            })
        });
        if has_self_loop {
            24.0_f32
        } else {
            14.0_f32
        }
    };

    ui.ctx().data_mut(|d| {
        d.insert_temp(
            cache_id,
            Arc::new(LeftGutterWidthCache {
                root: view.root.to_path_buf(),
                records_generation,
                timeline_generation,
                flow_generation,
                scope_work: scope_work.map(str::to_owned),
                dark,
                galley_epoch,
                scoped_len,
                scoped_fingerprint,
                active_peer_intent_count,
                gutter_w,
            }),
        );
    });
    gutter_w
}

fn layout_is_slim_rail(layout: &LayoutMetrics) -> bool {
    (layout.col2 == Rect::NOTHING && layout.col3 == Rect::NOTHING)
        || (layout.col1.left() - layout.gutter_x0) < SLIM_RAIL_MIN_GUTTER_FOR_PILLS
}

fn bezier_is_finite(ctrl: [Pos2; 4]) -> bool {
    ctrl.iter().all(|pt| pt.x.is_finite() && pt.y.is_finite())
}

#[allow(clippy::too_many_arguments)]
fn place_peer_pill_rect(
    ctrl: [Pos2; 4],
    pill_w: f32,
    pill_h: f32,
    min_x: f32,
    max_x: f32,
    body_clip: Rect,
    placed_pills: &[Rect],
) -> Option<Rect> {
    if !bezier_is_finite(ctrl)
        || !body_clip.is_finite()
        || !pill_w.is_finite()
        || !pill_h.is_finite()
        || !min_x.is_finite()
        || !max_x.is_finite()
        || min_x > max_x
    {
        return None;
    }
    let y_pad = 4.0_f32;
    if body_clip.height() < pill_h + y_pad * 2.0_f32 {
        return None;
    }
    let min_y = body_clip.top() + y_pad;
    let max_y = (body_clip.bottom() - pill_h - y_pad).max(min_y);

    let collides = |cand: Rect| -> bool {
        placed_pills.iter().any(|r| {
            (r.center().y - cand.center().y).abs() < PEER_PILL_MIN_DY
                || r.expand(2.5_f32).intersects(cand)
        })
    };

    // Pass A: sample from curve apex outward, clamping strictly inside the gutter & viewport
    for t in [0.50_f32, 0.40_f32, 0.60_f32, 0.30_f32, 0.70_f32, 0.22_f32, 0.78_f32] {
        let pt = cubic_bezier_point(ctrl, t);
        let x = (pt.x - pill_w * 0.5_f32).clamp(min_x, max_x);
        let y = (pt.y - pill_h * 0.5_f32).clamp(min_y, max_y);
        let cand = Rect::from_min_size(pos2(x, y), vec2(pill_w, pill_h));
        if !collides(cand) {
            return Some(cand);
        }
    }

    // Pass B: gentle vertical stagger around apex Y when two arcs share a midpoint Y
    let apex = cubic_bezier_point(ctrl, 0.50_f32);
    let base_x = (apex.x - pill_w * 0.5_f32).clamp(min_x, max_x);
    let raw_lo = (ctrl[0].y.min(ctrl[3].y) - 8.0_f32).clamp(min_y, max_y);
    let raw_hi = (ctrl[0].y.max(ctrl[3].y) + 8.0_f32 - pill_h).clamp(min_y, max_y);
    let arc_lo_y = raw_lo.min(raw_hi);
    let arc_hi_y = raw_lo.max(raw_hi);
    for step in [
        PEER_PILL_MIN_DY,
        -PEER_PILL_MIN_DY,
        PEER_PILL_MIN_DY * 1.85_f32,
        -PEER_PILL_MIN_DY * 1.85_f32,
        PEER_PILL_MIN_DY * 2.7_f32,
        -PEER_PILL_MIN_DY * 2.7_f32,
    ] {
        let y = (apex.y - pill_h * 0.5_f32 + step)
            .clamp(arc_lo_y, arc_hi_y)
            .clamp(min_y, max_y);
        let cand = Rect::from_min_size(pos2(base_x, y), vec2(pill_w, pill_h));
        if !collides(cand) {
            return Some(cand);
        }
    }

    None
}

fn place_slim_arc_hit(
    ctrl: [Pos2; 4],
    gutter_x0: f32,
    col1_left: f32,
    body_clip: Rect,
    placed: &[Rect],
) -> Option<Rect> {
    if !bezier_is_finite(ctrl)
        || !body_clip.is_finite()
        || !gutter_x0.is_finite()
        || !col1_left.is_finite()
    {
        return None;
    }
    let hit_w = 24.0_f32;
    let hit_h = 22.0_f32;
    let min_x = gutter_x0 + 2.0_f32;
    let max_x = (col1_left - hit_w - 2.0_f32).max(min_x);
    if body_clip.height() < hit_h + 4.0_f32 {
        return None;
    }
    let min_y = body_clip.top() + 2.0_f32;
    let max_y = (body_clip.bottom() - hit_h - 2.0_f32).max(min_y);
    for t in [0.50_f32, 0.38_f32, 0.62_f32, 0.28_f32, 0.72_f32, 0.20_f32, 0.80_f32] {
        let pt = cubic_bezier_point(ctrl, t);
        let cx = (pt.x - hit_w * 0.5_f32).clamp(min_x, max_x);
        let cy = (pt.y - hit_h * 0.5_f32).clamp(min_y, max_y);
        let cand = Rect::from_min_size(pos2(cx, cy), vec2(hit_w, hit_h));
        if !placed.iter().any(|r| r.intersects(cand)) {
            return Some(cand);
        }
    }
    None
}

struct PeerArc<'a> {
    idx_a: usize,
    idx_b: usize,
    id_a: &'a str,
    id_b: &'a str,
    rect_a: Rect,
    rect_b: Rect,
    count: u32,
    last_seq: i64,
    snippet: Option<&'a str>,
    dir_a_to_b: bool,
}

enum ActivePeerRelay<'a> {
    LiveIntent {
        from: &'a str,
        to: &'a str,
        forward: bool,
        work_id: Option<&'a str>,
        snippet: Option<&'a str>,
    },
    Hottest {
        handoff: &'a HottestHandoff,
        forward: bool,
    },
}

impl<'a> ActivePeerRelay<'a> {
    fn sender_id(&self) -> &'a str {
        match *self {
            Self::LiveIntent { from, .. } => from,
            Self::Hottest { handoff, .. } => handoff.from.as_str(),
        }
    }

    fn to_id(&self) -> &'a str {
        match *self {
            Self::LiveIntent { to, .. } => to,
            Self::Hottest { handoff, .. } => handoff.to.as_str(),
        }
    }

    fn forward(&self) -> bool {
        match *self {
            Self::LiveIntent { forward, .. } | Self::Hottest { forward, .. } => forward,
        }
    }

    fn work_hint(&self) -> Option<&'a str> {
        match *self {
            Self::LiveIntent { work_id, .. } => work_id,
            Self::Hottest { handoff, .. } => (!handoff.work_id.is_empty()).then_some(handoff.work_id.as_str()),
        }
    }

    fn is_live_intent(&self) -> bool {
        matches!(self, Self::LiveIntent { .. })
    }
}

fn peer_initial(model: &StageModel, id: &str) -> char {
    model
        .label(id)
        .trim()
        .chars()
        .find(|c| c.is_alphanumeric())
        .and_then(|c| c.to_uppercase().next())
        .unwrap_or('?')
}

/// Shaped dual-dot peer pill layout: `●A ↔ ●B · N` (resting) or `●A → ●B · N` (active relay).
#[derive(Clone)]
struct DualDotPill {
    left_galley: Arc<egui::Galley>,
    right_galley: Arc<egui::Galley>,
    pill_w: f32,
    pill_h: f32,
    pad_x: f32,
    dot_gap: f32,
    mid_gap: f32,
}

#[allow(clippy::too_many_arguments)]
fn shape_dual_dot_pill(
    ui: &Ui,
    first_init: char,
    second_init: char,
    directional: bool,
    is_live: bool,
    count_label: &str,
    max_w: f32,
    dark: bool,
) -> DualDotPill {
    let key = PeerPillCacheKey {
        first_init,
        second_init,
        directional,
        is_live,
        count_label: count_label.to_owned(),
        max_w_px: max_w.round() as i32,
        dark,
        galley_epoch: theme::galley_epoch(ui.ctx()),
    };
    if let Some(hit) = PEER_PILL_CACHE.with(|cell| cell.borrow().get(&key).cloned()) {
        return hit;
    }

    let sym = if directional { "→" } else { "↔" };
    let candidates: [(String, String, f32, f32, f32, f32); 3] = [
        // Spacious: `●A ↔ ●B · N`
        (
            format!("{first_init} {sym}"),
            format!("{second_init} · {count_label}"),
            8.8_f32,
            5.0_f32,
            2.5_f32,
            4.5_f32,
        ),
        // Tight: `●A↔●B·N`
        (
            format!("{first_init}{sym}"),
            format!("{second_init}·{count_label}"),
            8.4_f32,
            4.0_f32,
            2.0_f32,
            3.0_f32,
        ),
        // Ultra-compact: `●↔●·N`
        (
            sym.to_owned(),
            format!("·{count_label}"),
            8.2_f32,
            3.5_f32,
            1.8_f32,
            2.5_f32,
        ),
    ];

    let live_ring_extra = if is_live { 2.0_f32 } else { 0.0_f32 };
    let shape_one = |l_txt: &str,
                     r_txt: &str,
                     font_sz: f32,
                     pad_x: f32,
                     dot_gap: f32,
                     mid_gap: f32| {
        let lg = WidgetText::from(design::mono_bold(l_txt, font_sz)).into_galley(
            ui,
            Some(TextWrapMode::Extend),
            f32::INFINITY,
            TextStyle::Small,
        );
        let rg = WidgetText::from(design::mono_bold(r_txt, font_sz)).into_galley(
            ui,
            Some(TextWrapMode::Extend),
            f32::INFINITY,
            TextStyle::Small,
        );
        let total_w = pad_x * 2.0_f32
            + PEER_DOT_DIAM
            + dot_gap
            + live_ring_extra
            + lg.size().x
            + mid_gap
            + PEER_DOT_DIAM
            + dot_gap
            + rg.size().x;
        let pill_h = (lg.size().y.max(rg.size().y) + 4.0_f32).clamp(15.5_f32, 18.0_f32);
        let pill = DualDotPill {
            left_galley: lg,
            right_galley: rg,
            pill_w: total_w.min(max_w).ceil(),
            pill_h,
            pad_x,
            dot_gap,
            mid_gap,
        };
        (total_w, pill)
    };

    let mut shaped: Option<DualDotPill> = None;
    for (l_txt, r_txt, font_sz, pad_x, dot_gap, mid_gap) in &candidates {
        let (total_w, pill) = shape_one(l_txt, r_txt, *font_sz, *pad_x, *dot_gap, *mid_gap);
        let fits = total_w <= max_w;
        shaped = Some(pill);
        if fits {
            break;
        }
    }
    let result = match shaped {
        Some(pill) => pill,
        None => {
            let (l_txt, r_txt, font_sz, pad_x, dot_gap, mid_gap) = &candidates[2];
            shape_one(l_txt, r_txt, *font_sz, *pad_x, *dot_gap, *mid_gap).1
        }
    };
    PEER_PILL_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if cache.len() >= PEER_PILL_CACHE_LIMIT {
            cache.clear();
        }
        cache.insert(key, result.clone());
    });
    result
}

#[allow(clippy::too_many_arguments)]
fn paint_dual_dot_pill_contents(
    painter: &egui::Painter,
    pill_rect: Rect,
    pill: &DualDotPill,
    dot_a_col: Color32,
    dot_b_col: Color32,
    text_ink: Color32,
    live_pulse: Option<f32>,
) {
    let cy = pill_rect.center().y;
    let live_ring_extra = if live_pulse.is_some() { 2.0_f32 } else { 0.0_f32 };
    let content_w = PEER_DOT_DIAM
        + pill.dot_gap
        + live_ring_extra
        + pill.left_galley.size().x
        + pill.mid_gap
        + PEER_DOT_DIAM
        + pill.dot_gap
        + pill.right_galley.size().x;
    let mut x = (pill_rect.center().x - content_w * 0.5_f32).max(pill_rect.left() + pill.pad_x * 0.5_f32);

    // Dot A (4px colored persona dot + optional live pulse ring on active LiveIntent relays)
    let dot_a_center = pos2(x + PEER_DOT_R, cy);
    if let Some(breath) = live_pulse {
        painter.circle_stroke(
            dot_a_center,
            PEER_DOT_R + 1.45_f32,
            Stroke::new(0.95_f32, dot_a_col.gamma_multiply(0.50_f32 + 0.45_f32 * breath)),
        );
    }
    painter.circle_filled(dot_a_center, PEER_DOT_R, dot_a_col);
    x += PEER_DOT_DIAM + pill.dot_gap + live_ring_extra;

    // Left text (`A ↔` or `A →`)
    let lsz = pill.left_galley.size();
    painter.galley(
        pos2(x, cy - lsz.y * 0.5_f32),
        Arc::clone(&pill.left_galley),
        text_ink,
    );
    x += lsz.x + pill.mid_gap;

    // Dot B (4px colored persona dot)
    painter.circle_filled(pos2(x + PEER_DOT_R, cy), PEER_DOT_R, dot_b_col);
    x += PEER_DOT_DIAM + pill.dot_gap;

    // Right text (`B · N`)
    let rsz = pill.right_galley.size();
    painter.galley(
        pos2(x, cy - rsz.y * 0.5_f32),
        Arc::clone(&pill.right_galley),
        text_ink,
    );
}

pub(super) fn paint_right_arrowhead(
    painter: &egui::Painter,
    tip: Pos2,
    length: f32,
    half_height: f32,
    color: Color32,
) {
    let pts = vec![
        tip,
        pos2(tip.x - length, tip.y - half_height),
        pos2(tip.x - length, tip.y + half_height),
    ];
    painter.add(Shape::convex_polygon(pts, color, Stroke::NONE));
}

/// Origin pearl painted at the sender's departure port on the active/latest peer relay.
fn paint_origin_pearl(painter: &egui::Painter, center: Pos2, tone: Color32, alpha: f32, dark: bool) {
    painter.circle_filled(center, 2.85_f32, tone.gamma_multiply(alpha));
    let core = if dark {
        Color32::from_rgba_unmultiplied(250, 246, 238, (220.0_f32 * alpha) as u8)
    } else {
        Color32::from_rgba_unmultiplied(255, 255, 255, (235.0_f32 * alpha) as u8)
    };
    painter.circle_filled(center, 1.15_f32, core);
}

/// Determine whether a peer collaboration arc belongs primarily to an Evening Tea social room.
fn arc_is_social_tea(
    view: &View,
    id_a: &str,
    id_b: &str,
    last_seq: i64,
    work_hint: Option<&str>,
) -> bool {
    let model = view.model;
    if let Some(wid) = work_hint {
        if let Some(w) = model.work(wid) {
            return w.is_social();
        }
    }
    if last_seq > 0 {
        if let Some(entry) = model.entry(last_seq) {
            if let Some(w) = model.work(&entry.work) {
                return w.is_social();
            }
        }
    }
    if let Some(wid) = view.scope_work {
        if let Some(w) = model.work(wid) {
            return w.is_social();
        }
    }
    let shares_open_social = model.works.iter().any(|w| {
        w.is_open()
            && w.is_social()
            && (w.members.iter().any(|m| m == id_a) || w.invited_members.iter().any(|m| m == id_a))
            && (w.members.iter().any(|m| m == id_b) || w.invited_members.iter().any(|m| m == id_b))
    });
    let shares_open_task = model.works.iter().any(|w| {
        w.is_open()
            && !w.is_social()
            && (w.members.iter().any(|m| m == id_a) || w.invited_members.iter().any(|m| m == id_a))
            && (w.members.iter().any(|m| m == id_b) || w.invited_members.iter().any(|m| m == id_b))
    });
    shares_open_social && !shares_open_task
}

/// Single-draw-call directional sender→recipient gradient Bézier ribbon `egui::Mesh`.
/// Falls back cleanly to a single `CubicBezierShape` on `software_gl`.
#[allow(clippy::too_many_arguments)]
fn paint_gradient_bezier_ribbon(
    painter: &egui::Painter,
    ctrl: [Pos2; 4],
    width: f32,
    col_start: Color32,
    col_end: Color32,
    segments: usize,
    soft_gl: bool,
) {
    if !bezier_is_finite(ctrl) || !width.is_finite() || width <= 0.0_f32 {
        return;
    }
    if soft_gl {
        paint_bezier_solid(
            painter,
            ctrl,
            Stroke::new(width, col_start.lerp_to_gamma(col_end, 0.55_f32)),
        );
        return;
    }
    let steps = segments.max(10);
    design::paint_pooled_mesh(painter, (steps + 1) * 2, steps * 2, |mesh| {
        mesh.reserve_vertices((steps + 1) * 2);
        mesh.reserve_triangles(steps * 2);
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let pt = cubic_bezier_point(ctrl, t);
            let tang = cubic_bezier_tangent(ctrl, t);
            let len = tang.length();
            let normal = if len > 1e-4_f32 {
                vec2(-tang.y / len, tang.x / len)
            } else {
                vec2(0.0_f32, 1.0_f32)
            };
            let half_w = width * (0.44_f32 + 0.14_f32 * t);
            let col = col_start.lerp_to_gamma(col_end, t);
            mesh.colored_vertex(pt + normal * half_w, col);
            mesh.colored_vertex(pt - normal * half_w, col);
        }
        for i in 0..steps as u32 {
            let r0 = i * 2;
            let r1 = r0 + 2;
            mesh.add_triangle(r0, r0 + 1, r1 + 1);
            mesh.add_triangle(r0, r1 + 1, r1);
        }
    });
}

/// Single-draw-call tapered comet packet + recipient rim-ripple flash on arrival.
/// Eliminates the `rem_euclid` tail-wraparound teleport bug completely: `cycle_t` runs
/// over `[0.0, 1.24)` and tail samples are strictly clamped to `[0.0, 1.0]`.
#[allow(clippy::too_many_arguments)]
fn paint_bezier_comet(
    painter: &egui::Painter,
    ctrl: [Pos2; 4],
    col_start: Color32,
    col_end: Color32,
    cycle_t: f32,
    forward: bool,
    tail_len: f32,
    intensity: f32,
    soft_gl: bool,
    dark: bool,
) {
    if !bezier_is_finite(ctrl)
        || !cycle_t.is_finite()
        || !tail_len.is_finite()
        || !intensity.is_finite()
        || tail_len <= 0.0_f32
        || intensity <= 0.0_f32
    {
        return;
    }
    let dst_pt = if forward { ctrl[3] } else { ctrl[0] };

    // Arrival rim-ripple flash when head crosses destination (`1.0 <= cycle_t < 1.24`)
    if cycle_t >= 1.0_f32 && !soft_gl {
        let u = ((cycle_t - 1.0_f32) / 0.24_f32).clamp(0.0_f32, 1.0_f32);
        let fade = (1.0_f32 - u) * (1.0_f32 - u) * intensity;
        if fade > 0.02_f32 {
            let r = 3.2_f32 + 10.5_f32 * u;
            painter.circle_stroke(
                dst_pt,
                r,
                Stroke::new(1.3_f32, col_end.gamma_multiply(0.72_f32 * fade)),
            );
        }
    }

    let head_u = cycle_t.min(1.0_f32);
    let tail_u = (cycle_t - tail_len).max(0.0_f32);
    if head_u <= tail_u + 0.005_f32 {
        return;
    }

    let map_t = |u: f32| if forward { u } else { 1.0_f32 - u };
    let head_pt = cubic_bezier_point(ctrl, map_t(head_u));

    if soft_gl {
        if cycle_t < 1.0_f32 {
            let head_col = col_start.lerp_to_gamma(col_end, head_u);
            let bead_col = if dark {
                head_col
            } else {
                head_col.lerp_to_gamma(Color32::from_rgb(24, 20, 16), 0.28_f32)
            };
            painter.circle_filled(
                head_pt,
                2.6_f32,
                bead_col.gamma_multiply(0.92_f32 * intensity),
            );
        }
        return;
    }

    // Build ONE tapered ribbon `egui::Mesh` over 10 segments (zero wraparound teleport)
    const SEGS: usize = 10;
    design::paint_pooled_mesh(painter, (SEGS + 1) * 2, SEGS * 2, |mesh| {
        mesh.reserve_vertices((SEGS + 1) * 2);
        mesh.reserve_triangles(SEGS * 2);
        for i in 0..=SEGS {
            let frac = i as f32 / SEGS as f32; // 0 = tail tip, 1 = comet head
            let u = egui::lerp(tail_u..=head_u, frac);
            let t = map_t(u);
            let pt = cubic_bezier_point(ctrl, t);
            let tang = cubic_bezier_tangent(ctrl, t);
            let len = tang.length();
            let normal = if len > 1e-4_f32 {
                vec2(-tang.y / len, tang.x / len)
            } else {
                vec2(0.0_f32, 1.0_f32)
            };
            let half_w = 0.25_f32 + 2.45_f32 * frac * frac;
            let alpha = (frac * frac) * 0.92_f32 * intensity;
            let col = col_start.lerp_to_gamma(col_end, u).gamma_multiply(alpha);
            mesh.colored_vertex(pt + normal * half_w, col);
            mesh.colored_vertex(pt - normal * half_w, col);
        }
        for i in 0..SEGS as u32 {
            let r0 = i * 2;
            let r1 = r0 + 2;
            mesh.add_triangle(r0, r0 + 1, r1 + 1);
            mesh.add_triangle(r0, r1 + 1, r1);
        }
    });

    // Crisp core bead at head while in flight:
    // Obsidian Dark uses an incandescent ivory pinpoint; Paper Light uses a dark-inked jewel
    // core framed by a subtle cream rim so it never washes out against warm paper.
    if cycle_t < 1.0_f32 {
        let env =
            (cycle_t / 0.08_f32).min(1.0_f32) * ((1.0_f32 - cycle_t) / 0.08_f32).min(1.0_f32);
        let head_alpha = (env * intensity).clamp(0.0_f32, 1.0_f32);
        if dark {
            painter.circle_filled(
                head_pt,
                1.45_f32,
                Color32::from_rgba_unmultiplied(255, 253, 245, (230.0_f32 * head_alpha) as u8),
            );
        } else {
            let jewel_col = col_start.lerp_to_gamma(col_end, head_u);
            let dark_core = jewel_col.lerp_to_gamma(Color32::from_rgb(24, 20, 16), 0.42_f32);
            painter.circle_filled(
                head_pt,
                2.25_f32,
                Color32::from_rgba_unmultiplied(252, 248, 240, (225.0_f32 * head_alpha) as u8),
            );
            painter.circle_filled(
                head_pt,
                1.55_f32,
                dark_core.gamma_multiply(0.96_f32 * head_alpha),
            );
        }
    }
}

/// Zero-allocation boolean constructive-clash check between two peers.
fn has_peer_clash(view: &View, id_a: &str, id_b: &str) -> bool {
    for work in view.model.works.iter().filter(|w| w.is_open()) {
        for ag in work
            .agreements
            .iter()
            .filter(|a| a.is_active() && a.dissented > 0)
        {
            let pos_a = ag
                .member_positions
                .iter()
                .find(|(p, _)| p == id_a)
                .map(|(_, s)| s.as_str());
            let pos_b = ag
                .member_positions
                .iter()
                .find(|(p, _)| p == id_b)
                .map(|(_, s)| s.as_str());
            if matches!(
                (pos_a, pos_b),
                (Some("dissent"), Some("endorse")) | (Some("endorse"), Some("dissent"))
            ) {
                return true;
            }
        }
    }
    let (ab, ba) = view.flow.pair_summary(id_a, id_b);
    if ab.is_some_and(|e| e.problem_count > 0) || ba.is_some_and(|e| e.problem_count > 0) {
        return true;
    }
    for d in view.model.deliveries.iter() {
        let concern = (d.owner == id_a
            && d.peer_review_items
                .iter()
                .any(|(r, v, _, _)| r == id_b && v.eq_ignore_ascii_case("concern")))
            || (d.owner == id_b
                && d.peer_review_items
                    .iter()
                    .any(|(r, v, _, _)| r == id_a && v.eq_ignore_ascii_case("concern")));
        if concern {
            return true;
        }
    }
    if let (Some(pa), Some(pb)) = (view.model.persona(id_a), view.model.persona(id_b)) {
        let n = pa.radar_live.len().min(pb.radar_live.len());
        if n >= 6 {
            let mut sum_l1 = 0.0_f32;
            let mut opposing = 0usize;
            for (&(_, va), &(_, vb)) in pa.radar_live.iter().zip(pb.radar_live.iter()) {
                if va.is_finite() && vb.is_finite() {
                    sum_l1 += (va - vb).abs();
                    if va * vb < -0.15_f32 {
                        opposing += 1;
                    }
                }
            }
            let mean_l1 = sum_l1 / n as f32;
            if mean_l1 >= 0.65_f32 && opposing >= 3 {
                return true;
            }
        }
    }
    false
}

/// Generation-cached constructive-clash predicate (`O(1)` zero-alloc hit per frame).
fn has_peer_clash_cached(view: &View, id_a: &str, id_b: &str) -> bool {
    let (lo, hi) = if id_a <= id_b {
        (id_a, id_b)
    } else {
        (id_b, id_a)
    };
    let records_gen = view.model.records_generation;
    let flow_gen = view.flow.generation;
    if let Some(hit) = PEER_CLASH_CACHE.with(|cell| {
        let borrow = cell.borrow();
        let cache = borrow.as_ref()?;
        if cache.root != view.root
            || cache.records_generation != records_gen
            || cache.flow_generation != flow_gen
        {
            return None;
        }
        cache.pairs.get(lo).and_then(|inner| inner.get(hi)).copied()
    }) {
        return hit;
    }
    let val = has_peer_clash(view, lo, hi);
    PEER_CLASH_CACHE.with(|cell| {
        let mut slot = cell.borrow_mut();
        let reset = slot.as_ref().is_none_or(|c| {
            c.root != view.root
                || c.records_generation != records_gen
                || c.flow_generation != flow_gen
        });
        if reset {
            *slot = Some(PeerClashCache {
                root: view.root.to_path_buf(),
                records_generation: records_gen,
                flow_generation: flow_gen,
                pairs: HashMap::new(),
            });
        }
        if let Some(cache) = slot.as_mut() {
            if cache.pairs.len() >= 128 {
                cache.pairs.clear();
            }
            cache
                .pairs
                .entry(lo.to_owned())
                .or_default()
                .insert(hi.to_owned(), val);
        }
    });
    val
}

/// Real-data-only constructive clash tooltip builder (invoked lazily ONLY when hovered).
fn detect_peer_clash(view: &View, id_a: &str, id_b: &str) -> Option<String> {
    // 1. Direct dissent vs endorse on any active shared agreement
    for work in view.model.works.iter().filter(|w| w.is_open()) {
        for ag in work
            .agreements
            .iter()
            .filter(|a| a.is_active() && a.dissented > 0)
        {
            let pos_a = ag
                .member_positions
                .iter()
                .find(|(p, _)| p == id_a)
                .map(|(_, s)| s.as_str());
            let pos_b = ag
                .member_positions
                .iter()
                .find(|(p, _)| p == id_b)
                .map(|(_, s)| s.as_str());
            if matches!(
                (pos_a, pos_b),
                (Some("dissent"), Some("endorse")) | (Some("endorse"), Some("dissent"))
            ) {
                return Some(format!("Dissented on agreement “{}”", clip(&ag.title, 48)));
            }
        }
    }
    // 2. Peer review concern or flow problem between the pair
    let (ab, ba) = view.flow.pair_summary(id_a, id_b);
    if ab.is_some_and(|e| e.problem_count > 0) || ba.is_some_and(|e| e.problem_count > 0) {
        return Some("Constructive tension / review issue raised between peers".to_owned());
    }
    for d in view.model.deliveries.iter() {
        let concern = (d.owner == id_a
            && d.peer_review_items
                .iter()
                .any(|(r, v, _, _)| r == id_b && v.eq_ignore_ascii_case("concern")))
            || (d.owner == id_b
                && d.peer_review_items
                    .iter()
                    .any(|(r, v, _, _)| r == id_a && v.eq_ignore_ascii_case("concern")));
        if concern {
            return Some(format!("Peer review concern on “{}”", clip(&d.title, 44)));
        }
    }
    // 3. Strong behavioral temperament opposition on live 12-axis inclinations
    if let (Some(pa), Some(pb)) = (view.model.persona(id_a), view.model.persona(id_b)) {
        let n = pa.radar_live.len().min(pb.radar_live.len());
        if n >= 6 {
            let mut sum_l1 = 0.0_f32;
            let mut opposing = 0usize;
            for i in 0..n {
                let va = pa.radar_live[i].1;
                let vb = pb.radar_live[i].1;
                sum_l1 += (va - vb).abs();
                if va * vb < -0.15_f32 {
                    opposing += 1;
                }
            }
            let mean_l1 = sum_l1 / n as f32;
            if mean_l1 >= 0.65_f32 && opposing >= 3 {
                return Some(format!(
                    "Temperament divergence (mean Δ {mean_l1:.2}, {opposing} opposing axes)"
                ));
            }
        }
    }
    None
}

/// Brass/coral rotated `≠` constructive-clash diamond painted at `center`.
fn paint_clash_diamond(painter: &egui::Painter, center: Pos2, p: theme::Palette, dark: bool) {
    let r = 6.2_f32;
    let tone = p.amber.lerp_to_gamma(super::CORAL_ISSUE, 0.52_f32);
    let fill = p
        .panel
        .lerp_to_gamma(tone, if dark { 0.34_f32 } else { 0.22_f32 });
    let ink = p.ink_on(tone, fill);
    let pts = vec![
        pos2(center.x, center.y - r),
        pos2(center.x + r, center.y),
        pos2(center.x, center.y + r),
        pos2(center.x - r, center.y),
    ];
    painter.add(Shape::convex_polygon(pts, fill, Stroke::new(1.05_f32, ink)));
    painter.text(
        center,
        Align2::CENTER_CENTER,
        "≠",
        FontId::monospace(8.8_f32),
        ink,
    );
}

#[inline]
fn find_scoped_persona<'a>(
    scoped_personas: &[&'a PersonaNow],
    id: &str,
) -> Option<&'a PersonaNow> {
    scoped_personas.iter().copied().find(|pr| pr.id.as_str() == id)
}

#[inline]
fn find_visible_persona(persona_order: &[(&str, Rect)], id: &str) -> Option<(usize, Rect)> {
    persona_order
        .iter()
        .enumerate()
        .find_map(|(i, &(vid, rect))| (vid == id).then_some((i, rect)))
}

#[allow(clippy::too_many_arguments)]
fn paint_self_iteration_loops(
    painter: &egui::Painter,
    view: &View,
    layout: &LayoutMetrics,
    scoped_personas: &[&PersonaNow],
    persona_order: &[(&str, Rect)],
    active_lit: &LitSet,
    time: f64,
    animating: bool,
    p: theme::Palette,
    dark: bool,
) {
    let soft_gl = design::is_software_gl();
    for &(pid, rect) in persona_order {
        let person = find_scoped_persona(scoped_personas, pid);
        let eff_work = view
            .scope_work
            .or_else(|| person.and_then(|pr| pr.work.as_deref()));
        let flow_p = view.flow.persona_for_scope(pid, eff_work);
        let streak = flow_p.map_or(0, |fp| fp.self_iteration_streak);
        let is_self_loop = flow_p
            .and_then(|fp| fp.last_passed_to.as_ref())
            .is_some_and(|t| matches!(t, RelayTarget::SelfLoop { .. }));
        if !(streak >= 2 || is_self_loop) {
            continue;
        }

        let cy = rect.center().y;
        let x = rect.left();
        // Tuck cleanly left of `card.left()` inside the wider left-gutter peer arcs.
        let max_depth = if layout_is_slim_rail(layout) {
            11.5_f32
        } else {
            15.0_f32
        };
        let loop_depth = max_depth.min((x - layout.gutter_x0 - 4.0_f32).max(8.0_f32));
        let ctrl_dx = loop_depth * 1.333_f32;
        let p0 = pos2(x, cy - 9.0_f32);
        let p3 = pos2(x, cy + 9.0_f32);
        let ctrl = [
            p0,
            pos2(x - ctrl_dx, cy - 11.5_f32),
            pos2(x - ctrl_dx, cy + 11.5_f32),
            p3,
        ];

        let is_live = person.is_some_and(|pr| pr.state.is_live());
        let is_lit = active_lit.is_empty() || active_lit.has_persona(pid);
        let base_col = if is_live {
            p.amber.lerp_to_gamma(p.ink(TEAL), 0.35_f32)
        } else {
            p.amber
        };
        let alpha = if !is_lit {
            if dark { 0.16_f32 } else { 0.24_f32 }
        } else if is_live {
            0.90_f32
        } else if dark {
            0.74_f32
        } else {
            0.82_f32
        };
        let loop_col = p.ink(base_col).gamma_multiply(alpha);

        // Software-GL guard #1: bloom stroke & orb halo skipped on software GL
        if !soft_gl && is_live && is_lit {
            paint_bezier_solid(
                painter,
                ctrl,
                Stroke::new(3.6_f32, loop_col.gamma_multiply(0.18_f32)),
            );
        }
        paint_bezier_solid(painter, ctrl, Stroke::new(1.35_f32, loop_col));
        painter.circle_filled(p0, 1.8_f32, loop_col);
        paint_right_arrowhead(
            painter,
            pos2(p3.x - 0.5_f32, p3.y),
            4.5_f32,
            2.1_f32,
            loop_col,
        );

        // Orbiting dot ONLY when `animating && is_live`; completely static at 0.0 Hz idle!
        if animating && is_live && is_lit {
            let t = ((time * 0.65_f64 + phase_for(pid)) % 1.0_f64) as f32;
            let pt = cubic_bezier_point(ctrl, t);
            let orb_col = p.ink(base_col);
            if !soft_gl {
                painter.circle_filled(pt, 4.0_f32, orb_col.gamma_multiply(0.22_f32));
            }
            painter.circle_filled(pt, 2.0_f32, orb_col.gamma_multiply(0.95_f32));
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_peer_arcs(
    ui: &mut Ui,
    painter: &egui::Painter,
    view: &View,
    layout: &LayoutMetrics,
    scoped_personas: &[&PersonaNow],
    persona_order: &[(&str, Rect)],
    active_lit: &LitSet,
    time: f64,
    animating: bool,
    focus: &mut Focus,
    actions: &mut Actions,
    p: theme::Palette,
    dark: bool,
) {
    if persona_order.len() < 2 {
        paint_self_iteration_loops(
            painter,
            view,
            layout,
            scoped_personas,
            persona_order,
            active_lit,
            time,
            animating,
            p,
            dark,
        );
        return;
    }
    let soft_gl = design::is_software_gl();
    let model = view.model;

    let mut arcs: Vec<PeerArc<'_>> = Vec::new();
    for (i, &(id_a, rect_a)) in persona_order.iter().enumerate() {
        let Some(person_a) = find_scoped_persona(scoped_personas, id_a) else {
            continue;
        };
        for link in &person_a.peers {
            if link.count == 0 {
                continue;
            }
            let Some((j, rect_b)) = find_visible_persona(persona_order, link.peer.as_str()) else {
                continue;
            };
            if j <= i {
                continue;
            }
            let id_b = persona_order[j].0;
            let dir_a_to_b = match model.entry(link.last_seq) {
                Some(e) if e.actor == id_b && e.target == id_a => false,
                Some(e) if e.actor == id_a && e.target == id_b => true,
                _ => link.sent_count >= link.recv_count,
            };
            arcs.push(PeerArc {
                idx_a: i,
                idx_b: j,
                id_a,
                id_b,
                rect_a,
                rect_b,
                count: link.count,
                last_seq: link.last_seq,
                snippet: link.last_snippet.as_deref(),
                dir_a_to_b,
            });
        }
    }

    // Collect ALL live in-flight peer intents so multiple interacting pairs light up
    // immediately with simultaneous traveling comets.
    let live_intents = detect_live_peer_intents(view, scoped_personas, |id: &str| {
        find_visible_persona(persona_order, id).is_some()
    });
    for intent in &live_intents {
        if let (Some((i_from, r_from)), Some((i_to, r_to))) = (
            find_visible_persona(persona_order, intent.from),
            find_visible_persona(persona_order, intent.to),
        ) {
            let (idx_a, idx_b, id_a, id_b, rect_a, rect_b) = if i_from < i_to {
                (
                    i_from,
                    i_to,
                    persona_order[i_from].0,
                    persona_order[i_to].0,
                    r_from,
                    r_to,
                )
            } else {
                (
                    i_to,
                    i_from,
                    persona_order[i_to].0,
                    persona_order[i_from].0,
                    r_to,
                    r_from,
                )
            };
            if !arcs.iter().any(|a| a.idx_a == idx_a && a.idx_b == idx_b) {
                arcs.push(PeerArc {
                    idx_a,
                    idx_b,
                    id_a,
                    id_b,
                    rect_a,
                    rect_b,
                    count: 1,
                    last_seq: 0,
                    snippet: intent.snippet,
                    dir_a_to_b: i_from < i_to,
                });
            }
        }
    }

    // Dedicated peer-to-peer handoff tracker so broadcast/user messages never wipe out active relays.
    let flow_hottest = view.flow.hottest_peer_handoff_for(view.scope_work);
    if let Some(h) = flow_hottest {
        if h.from != h.to {
            if let (Some((i_from, r_from)), Some((i_to, r_to))) = (
                find_visible_persona(persona_order, h.from.as_str()),
                find_visible_persona(persona_order, h.to.as_str()),
            ) {
                let (idx_a, idx_b, id_a, id_b, rect_a, rect_b) = if i_from < i_to {
                    (
                        i_from,
                        i_to,
                        persona_order[i_from].0,
                        persona_order[i_to].0,
                        r_from,
                        r_to,
                    )
                } else {
                    (
                        i_to,
                        i_from,
                        persona_order[i_to].0,
                        persona_order[i_from].0,
                        r_to,
                        r_from,
                    )
                };
                if !arcs.iter().any(|a| a.idx_a == idx_a && a.idx_b == idx_b) {
                    arcs.push(PeerArc {
                        idx_a,
                        idx_b,
                        id_a,
                        id_b,
                        rect_a,
                        rect_b,
                        count: 1,
                        last_seq: h.seq.unwrap_or(0),
                        snippet: (!h.snippet.trim().is_empty()).then_some(h.snippet.as_str()),
                        dir_a_to_b: i_from < i_to,
                    });
                }
            }
        }
    }

    if arcs.is_empty() {
        paint_self_iteration_loops(
            painter,
            view,
            layout,
            scoped_personas,
            persona_order,
            active_lit,
            time,
            animating,
            p,
            dark,
        );
        return;
    }

    // Map every arc to its live in-flight relay or hottest handoff (supports multiple simultaneous live relays!)
    let mut active_relays: BTreeMap<usize, ActivePeerRelay<'_>> = BTreeMap::new();
    for intent in &live_intents {
        if let Some((idx, forward)) = arcs.iter().enumerate().find_map(|(idx, arc)| {
            if intent.from == arc.id_a && intent.to == arc.id_b {
                Some((idx, true))
            } else if intent.from == arc.id_b && intent.to == arc.id_a {
                Some((idx, false))
            } else {
                None
            }
        }) {
            active_relays.entry(idx).or_insert(ActivePeerRelay::LiveIntent {
                from: intent.from,
                to: intent.to,
                forward,
                work_id: intent.work_id,
                snippet: intent.snippet,
            });
        }
    }
    let hottest_arc_idx: Option<usize> = flow_hottest.and_then(|h| {
        arcs.iter().enumerate().find_map(|(idx, arc)| {
            let forward = if h.from == arc.id_a && h.to == arc.id_b {
                Some(true)
            } else if h.from == arc.id_b && h.to == arc.id_a {
                Some(false)
            } else {
                None
            }?;
            // Suppress stale historical `Hottest` promotion whenever genuine live peer intents
            // are active so historical bonds remain resting/luminous and ONLY live intents fire
            // blooming ribbons + comets.
            if live_intents.is_empty() {
                active_relays.entry(idx).or_insert(ActivePeerRelay::Hottest {
                    handoff: h,
                    forward,
                });
            }
            Some(idx)
        })
    });

    // Identify the top 2 active/recent peer strands for full luminous opacity + permanent pills.
    // All remaining historical arcs are softly ghosted at 10% opacity with NO permanent pill wall
    // (revealing full chords & pills cleanly on hover or focus).
    let mut recency_ranked: Vec<usize> = (0..arcs.len()).collect();
    recency_ranked.sort_by(|&a, &b| {
        let a_live = active_relays.get(&a).is_some_and(ActivePeerRelay::is_live_intent);
        let b_live = active_relays.get(&b).is_some_and(ActivePeerRelay::is_live_intent);
        let a_hot = hottest_arc_idx == Some(a);
        let b_hot = hottest_arc_idx == Some(b);
        b_live
            .cmp(&a_live)
            .then_with(|| b_hot.cmp(&a_hot))
            .then_with(|| arcs[b].last_seq.cmp(&arcs[a].last_seq))
            .then_with(|| arcs[b].count.cmp(&arcs[a].count))
    });
    let mut luminous_arc_indices: BTreeSet<usize> = recency_ranked
        .iter()
        .copied()
        .take(MAX_LUMINOUS_PEER_ARCS)
        .collect();
    for (&idx, relay) in &active_relays {
        if relay.is_live_intent() {
            luminous_arc_indices.insert(idx);
        }
    }

    // Stagger per-card left-edge anchor ports vertically (±8px around card.center().y)
    // ordered by target index so curves never collide on one pixel or cross near the edge.
    let mut ports_by_persona: BTreeMap<&str, Vec<(usize, usize)>> = BTreeMap::new();
    for (idx, arc) in arcs.iter().enumerate() {
        ports_by_persona
            .entry(arc.id_a)
            .or_default()
            .push((idx, arc.idx_b));
        ports_by_persona
            .entry(arc.id_b)
            .or_default()
            .push((idx, arc.idx_a));
    }
    let mut port_dy: BTreeMap<(usize, &str), f32> = BTreeMap::new();
    for (pid, mut list) in ports_by_persona {
        list.sort_by_key(|&(arc_idx, target_idx)| (target_idx, arc_idx));
        let n = list.len();
        let rect_h = find_visible_persona(persona_order, pid).map_or(48.0_f32, |(_, r)| r.height());
        let spread = if rect_h <= 1.0_f32 {
            8.0_f32
        } else {
            8.0_f32.min((rect_h * 0.28_f32).max(3.0_f32))
        };
        for (slot, (arc_idx, _)) in list.into_iter().enumerate() {
            let dy = if n <= 1 {
                0.0_f32
            } else {
                let frac = slot as f32 / (n - 1) as f32;
                egui::lerp(-spread..=spread, frac)
            };
            port_dy.insert((arc_idx, pid), dy);
        }
    }

    // Paint ghosted historical arcs first, luminous resting arcs next, active relays LAST on top
    let mut draw_order: Vec<usize> = (0..arcs.len()).collect();
    draw_order.sort_by(|&a, &b| {
        let a_active = active_relays.contains_key(&a);
        let b_active = active_relays.contains_key(&b);
        let a_lum = luminous_arc_indices.contains(&a);
        let b_lum = luminous_arc_indices.contains(&b);
        a_active
            .cmp(&b_active)
            .then_with(|| a_lum.cmp(&b_lum))
            .then_with(|| arcs[a].count.cmp(&arcs[b].count))
    });

    let is_slim_rail = layout_is_slim_rail(layout);
    let mut placed_pills: Vec<Rect> = Vec::new();
    let mut dash_pts: Vec<Pos2> = Vec::new();

    struct RestingPillSpec {
        idx: usize,
        ctrl: [Pos2; 4],
        col_a: Color32,
        col_b: Color32,
        blended: Color32,
        endpoint_lit: bool,
        luminous: bool,
        is_invited: bool,
        is_tea: bool,
        has_clash: bool,
    }

    struct ActivePillSpec<'a> {
        idx: usize,
        ctrl: [Pos2; 4],
        relay: &'a ActivePeerRelay<'a>,
        from_base: Color32,
        to_base: Color32,
        from_col: Color32,
        to_col: Color32,
        endpoint_lit: bool,
        stroke_w: f32,
        bloom_dampen: f32,
        is_tea: bool,
        has_clash: bool,
    }

    struct ActiveComet {
        ctrl: [Pos2; 4],
        col_start: Color32,
        col_end: Color32,
        forward: bool,
        intensity: f32,
        speed: f64,
        phase: f64,
    }

    let mut pill_specs: Vec<RestingPillSpec> = Vec::new();
    let mut active_pill_specs: Vec<ActivePillSpec<'_>> = Vec::new();
    let mut active_comets: Vec<ActiveComet> = Vec::new();

    for idx in draw_order {
        let arc = &arcs[idx];
        let dy_a = port_dy.get(&(idx, arc.id_a)).copied().unwrap_or(0.0_f32);
        let dy_b = port_dy.get(&(idx, arc.id_b)).copied().unwrap_or(0.0_f32);
        let p0 = pos2(arc.rect_a.left(), arc.rect_a.center().y + dy_a);
        let p3 = pos2(arc.rect_b.left(), arc.rect_b.center().y + dy_b);
        let anchor_x = p0.x.min(p3.x);
        // For a symmetric horizontal-tangent cubic Bézier, apex X at t=0.5 is `anchor_x - 0.75 * depth`.
        let max_excursion = if is_slim_rail {
            18.0_f32.min((anchor_x - (layout.gutter_x0 + 5.0_f32)).max(8.0_f32))
        } else {
            (anchor_x - (layout.gutter_x0 + PEER_GUTTER_LEFT_PAD)).max(14.0_f32)
        };
        let frac = if persona_order.len() == 2 {
            0.85_f32
        } else {
            let span = arc.idx_b.saturating_sub(arc.idx_a) as f32;
            let stagger = ((arc.idx_a % 3) as f32) * 0.05_f32;
            (0.48_f32 + 0.17_f32 * (span - 1.0_f32).min(3.0_f32) + stagger)
                .clamp(0.48_f32, 0.96_f32)
        };
        let depth = (max_excursion * frac) / 0.75_f32;
        let ctrl = [p0, pos2(p0.x - depth, p0.y), pos2(p3.x - depth, p3.y), p3];

        let person_a = find_scoped_persona(scoped_personas, arc.id_a);
        let person_b = find_scoped_persona(scoped_personas, arc.id_b);
        let both_paused = person_a.is_some_and(|pr| pr.state == NowState::Paused)
            && person_b.is_some_and(|pr| pr.state == NowState::Paused);
        let bloom_dampen = if both_paused { 0.50_f32 } else { 1.0_f32 };
        let is_invited = person_a.is_some_and(|pr| pr.state == NowState::Invited)
            || person_b.is_some_and(|pr| pr.state == NowState::Invited);

        let raw_col_a = view.color(arc.id_a);
        let raw_col_b = view.color(arc.id_b);
        let col_a = p.ink(raw_col_a);
        let col_b = p.ink(raw_col_b);

        // Fix `V→S ×7` focus leak: on Focus::Work / Focus::Delivery / Focus::Outcome require
        // BOTH endpoints to be lit (`a_lit && b_lit`); only use `a_lit || b_lit` on Focus::Persona.
        let a_lit = active_lit.has_persona(arc.id_a);
        let b_lit = active_lit.has_persona(arc.id_b);
        let endpoint_lit = if active_lit.is_empty() {
            false
        } else if matches!(focus, Focus::Persona(_)) {
            a_lit || b_lit
        } else {
            a_lit && b_lit
        };
        let dimmed = !active_lit.is_empty() && !endpoint_lit;

        let stroke_w = if is_slim_rail {
            0.95_f32 + (arc.count as f32).ln().clamp(0.0_f32, 1.15_f32)
        } else {
            1.15_f32 + (arc.count as f32).ln().clamp(0.0_f32, 2.0_f32)
        };

        let has_clash = has_peer_clash_cached(view, arc.id_a, arc.id_b);

        if let Some(relay) = active_relays.get(&idx) {
            let forward = relay.forward();
            let is_tea = arc_is_social_tea(view, arc.id_a, arc.id_b, arc.last_seq, relay.work_hint());
            let from_base = view.color(relay.sender_id());
            let to_base = view.color(relay.to_id());
            let accent_lift = if is_tea { p.ink(p.amber) } else { p.ink(TEAL) };
            let from_col = p
                .ink(from_base)
                .lerp_to_gamma(accent_lift, if is_tea { 0.34_f32 } else { 0.25_f32 });
            let to_col = p
                .ink(to_base)
                .lerp_to_gamma(accent_lift, if is_tea { 0.34_f32 } else { 0.25_f32 });

            let inner_alpha = if relay.is_live_intent() && !dimmed {
                0.96_f32
            } else if endpoint_lit {
                0.94_f32
            } else if dimmed {
                if dark { 0.14_f32 } else { 0.22_f32 }
            } else if both_paused {
                if dark { 0.56_f32 } else { 0.64_f32 }
            } else if dark {
                0.84_f32
            } else {
                0.88_f32
            };
            let bloom_alpha = (if dimmed { 0.04_f32 } else { 0.16_f32 }) * bloom_dampen;

            // Software-GL guard #2: optical bloom skipped on software GL, dampened 50% when both Paused
            if !soft_gl && bloom_alpha > 0.01_f32 {
                let bloom_col = from_col.lerp_to_gamma(to_col, 0.5_f32);
                paint_bezier_solid(
                    painter,
                    ctrl,
                    Stroke::new(stroke_w + 3.2_f32, bloom_col.gamma_multiply(bloom_alpha)),
                );
            }

            let active_w = (stroke_w + 0.35_f32).max(1.8_f32);
            let (c_start, c_end) = if forward {
                (
                    from_col.gamma_multiply(inner_alpha),
                    to_col.gamma_multiply(inner_alpha),
                )
            } else {
                (
                    to_col.gamma_multiply(inner_alpha),
                    from_col.gamma_multiply(inner_alpha),
                )
            };
            if is_invited {
                sample_bezier_into(ctrl, 24, &mut dash_pts);
                painter.extend(Shape::dashed_line(
                    &dash_pts,
                    Stroke::new(active_w, p.ink(p.amber).gamma_multiply(inner_alpha)),
                    5.0_f32,
                    3.5_f32,
                ));
            } else {
                paint_gradient_bezier_ribbon(painter, ctrl, active_w, c_start, c_end, 18, soft_gl);
            }

            // Active / latest relay: origin pearl at sender + SINGLE filled arrowhead at receiver
            let (from_pt, to_pt) = if forward { (p0, p3) } else { (p3, p0) };
            paint_origin_pearl(painter, from_pt, from_col, inner_alpha.max(0.35_f32), dark);
            paint_right_arrowhead(
                painter,
                pos2(to_pt.x - 0.5_f32, to_pt.y),
                6.0_f32,
                2.5_f32,
                to_col.gamma_multiply(if dimmed { 0.30_f32 } else { 0.96_f32 }),
            );

            if !dimmed {
                let speed = if relay.is_live_intent() { 0.52_f64 } else { 0.38_f64 };
                active_comets.push(ActiveComet {
                    ctrl,
                    col_start: from_col,
                    col_end: to_col,
                    forward,
                    intensity: if relay.is_live_intent() {
                        1.0_f32
                    } else {
                        0.92_f32 * bloom_dampen
                    },
                    speed,
                    phase: phase_for(relay.sender_id()),
                });
            }
            active_pill_specs.push(ActivePillSpec {
                idx,
                ctrl,
                relay,
                from_base,
                to_base,
                from_col,
                to_col,
                endpoint_lit,
                stroke_w,
                bloom_dampen,
                is_tea,
                has_clash,
            });
            continue;
        }

        // Non-active peer bond: top-2 recent/focus-lit arcs render at crisp luminous opacity;
        // older historical bonds softly ghost at 10% opacity with NO permanent pill wall.
        let is_luminous = luminous_arc_indices.contains(&idx) || endpoint_lit;
        let is_tea = arc_is_social_tea(view, arc.id_a, arc.id_b, arc.last_seq, None);
        let warm = p.ink(p.amber);
        let draw_col_a = if is_invited {
            warm
        } else if is_tea {
            col_a.lerp_to_gamma(warm, 0.38_f32)
        } else {
            col_a
        };
        let draw_col_b = if is_invited {
            warm
        } else if is_tea {
            col_b.lerp_to_gamma(warm, 0.38_f32)
        } else {
            col_b
        };
        let blended = draw_col_a.lerp_to_gamma(draw_col_b, 0.5_f32);

        let alpha = if endpoint_lit {
            0.84_f32
        } else if dimmed || !is_luminous {
            // Softly ghost historical / unfocused arcs at ~10% opacity
            if dark { 0.10_f32 } else { 0.16_f32 }
        } else if both_paused {
            if dark { 0.28_f32 } else { 0.36_f32 }
        } else if is_tea {
            if dark { 0.44_f32 } else { 0.52_f32 }
        } else if dark {
            0.38_f32
        } else {
            0.48_f32
        };

        let draw_w = if is_luminous { stroke_w } else { 1.0_f32 };
        if is_invited {
            sample_bezier_into(ctrl, 24, &mut dash_pts);
            painter.extend(Shape::dashed_line(
                &dash_pts,
                Stroke::new(draw_w, warm.gamma_multiply(alpha.max(0.45_f32))),
                4.5_f32,
                3.5_f32,
            ));
        } else {
            paint_gradient_bezier_ribbon(
                painter,
                ctrl,
                draw_w,
                draw_col_a.gamma_multiply(alpha),
                draw_col_b.gamma_multiply(alpha),
                16,
                soft_gl,
            );
        }

        // Subtle circular port pins (`r = 2.0`) at resting endpoints; on luminous top-2 bonds
        // show a single directional chevron ONLY at the latest recipient port (never both ends!).
        let pin_alpha = if is_luminous {
            alpha.max(0.32_f32)
        } else {
            alpha.max(0.14_f32)
        };
        if is_luminous && !dimmed {
            let (src_pt, dst_pt, src_col, dst_col) = if arc.dir_a_to_b {
                (p0, p3, draw_col_a, draw_col_b)
            } else {
                (p3, p0, draw_col_b, draw_col_a)
            };
            painter.circle_filled(src_pt, 2.0_f32, src_col.gamma_multiply(pin_alpha));
            paint_right_arrowhead(
                painter,
                pos2(dst_pt.x - 0.5_f32, dst_pt.y),
                4.8_f32,
                2.0_f32,
                dst_col.gamma_multiply((alpha * 1.25_f32).clamp(0.35_f32, 0.88_f32)),
            );
        } else {
            painter.circle_filled(p0, 2.0_f32, draw_col_a.gamma_multiply(pin_alpha));
            painter.circle_filled(p3, 2.0_f32, draw_col_b.gamma_multiply(pin_alpha));
        }

        pill_specs.push(RestingPillSpec {
            idx,
            ctrl,
            col_a: raw_col_a,
            col_b: raw_col_b,
            blended,
            endpoint_lit,
            luminous: is_luminous && !dimmed,
            is_invited,
            is_tea,
            has_clash,
        });
    }

    // Tucked left-gutter `↻` self-iteration loops cleanly inside peer arcs
    paint_self_iteration_loops(
        painter,
        view,
        layout,
        scoped_personas,
        persona_order,
        active_lit,
        time,
        animating,
        p,
        dark,
    );

    // Simultaneous live directional tapered comets along ALL active peer relays (ZERO rem_euclid teleport!)
    if animating {
        for comet in active_comets {
            let cycle_t = ((time * comet.speed + comet.phase) % 1.24_f64) as f32;
            paint_bezier_comet(
                painter,
                comet.ctrl,
                comet.col_start,
                comet.col_end,
                cycle_t,
                comet.forward,
                0.20_f32,
                comet.intensity,
                soft_gl,
                dark,
            );
        }
    }

    if is_slim_rail {
        // Slim Delta Rail mode (`CHANGES` view): suppress text pills so crushed labels never paint
        // over persona card borders; keep thin curves inside the narrow gutter with apex hover tips.
        let mut placed_hits: Vec<Rect> = Vec::new();
        for spec in &active_pill_specs {
            let arc = &arcs[spec.idx];
            if let Some(hit_rect) = place_slim_arc_hit(
                spec.ctrl,
                layout.gutter_x0,
                layout.col1.left(),
                layout.body_clip,
                &placed_hits,
            ) {
                placed_hits.push(hit_rect);
                let hit_id = match spec.relay {
                    ActivePeerRelay::Hottest { handoff, .. } => {
                        ui.id().with(("peer-hottest-rail-arc", handoff.relay_id))
                    }
                    ActivePeerRelay::LiveIntent { from, to, .. } => {
                        ui.id().with(("peer-live-rail-arc", *from, *to))
                    }
                };
                let resp = ui
                    .interact(hit_rect, hit_id, Sense::click())
                    .on_hover_cursor(CursorIcon::PointingHand);
                let hovered = resp.hovered();
                let resp = if hovered {
                    // Software-GL guard #3: slim-rail hover bloom skipped on software GL
                    if !soft_gl {
                        let bloom_col = spec.from_col.lerp_to_gamma(spec.to_col, 0.5_f32);
                        paint_bezier_solid(
                            painter,
                            spec.ctrl,
                            Stroke::new(
                                spec.stroke_w + 3.0_f32,
                                bloom_col.gamma_multiply(0.24_f32 * spec.bloom_dampen),
                            ),
                        );
                    }
                    let (cs, ce) = if spec.relay.forward() {
                        (spec.from_col, spec.to_col)
                    } else {
                        (spec.to_col, spec.from_col)
                    };
                    paint_gradient_bezier_ribbon(
                        painter,
                        spec.ctrl,
                        (spec.stroke_w + 0.6_f32).max(1.8_f32),
                        cs,
                        ce,
                        18,
                        soft_gl,
                    );
                    let to_pt = if spec.relay.forward() {
                        spec.ctrl[3]
                    } else {
                        spec.ctrl[0]
                    };
                    paint_right_arrowhead(
                        painter,
                        pos2(to_pt.x - 0.5_f32, to_pt.y),
                        5.2_f32,
                        2.2_f32,
                        spec.to_col,
                    );
                    painter.circle_filled(hit_rect.center(), 3.2_f32, spec.from_col);
                    if tooltips_allowed(ui, view) {
                        let from_name = model.label(spec.relay.sender_id());
                        let to_name = model.label(spec.relay.to_id());
                        let mut tip = match spec.relay {
                            ActivePeerRelay::Hottest { handoff, .. } => {
                                let snip = handoff.snippet.trim();
                                if !snip.is_empty() {
                                    format!(
                                        "{from_name} → {to_name} · {} exchanges\n{}\nClick to inspect in Flow & Outputs",
                                        arc.count,
                                        clip(snip, 140),
                                    )
                                } else {
                                    format!(
                                        "{from_name} → {to_name} · {} exchanges\nClick to inspect in Flow & Outputs",
                                        arc.count,
                                    )
                                }
                            }
                            ActivePeerRelay::LiveIntent { snippet, .. } => match snippet {
                                Some(s) => format!("{from_name} → {to_name} (live)\n{}", clip(s, 140)),
                                None => format!("{from_name} → {to_name} (live)"),
                            },
                        };
                        if spec.has_clash {
                            if let Some(c) = detect_peer_clash(view, arc.id_a, arc.id_b) {
                                tip.push_str(&format!("\n≠ {c}"));
                            }
                        }
                        resp.on_hover_text(tip)
                    } else {
                        resp
                    }
                } else {
                    resp
                };
                if resp.clicked() {
                    match spec.relay {
                        ActivePeerRelay::Hottest { handoff, .. } => {
                            actions.push(Action::InspectFlowRelay {
                                relay_id: handoff.relay_id,
                                expand: false,
                            });
                        }
                        ActivePeerRelay::LiveIntent { from, .. } => {
                            *focus = Focus::Persona((*from).to_owned());
                        }
                    }
                }
            }
        }

        pill_specs.sort_by(|a, b| arcs[b.idx].count.cmp(&arcs[a.idx].count));
        for spec in pill_specs {
            let arc = &arcs[spec.idx];
            let Some(hit_rect) = place_slim_arc_hit(
                spec.ctrl,
                layout.gutter_x0,
                layout.col1.left(),
                layout.body_clip,
                &placed_hits,
            ) else {
                continue;
            };
            placed_hits.push(hit_rect);
            let resp = ui
                .interact(
                    hit_rect,
                    ui.id().with(("peer-arc-rail-hit", arc.id_a, arc.id_b)),
                    Sense::click(),
                )
                .on_hover_cursor(CursorIcon::PointingHand);
            let hovered = resp.hovered();
            let resp = if hovered {
                let hover_w = 1.3_f32 + (arc.count as f32).ln().clamp(0.0_f32, 1.8_f32);
                paint_gradient_bezier_ribbon(
                    painter,
                    spec.ctrl,
                    hover_w,
                    p.ink(spec.col_a).gamma_multiply(0.90_f32),
                    p.ink(spec.col_b).gamma_multiply(0.90_f32),
                    16,
                    soft_gl,
                );
                let (src_pt, dst_pt, src_c, dst_c) = if arc.dir_a_to_b {
                    (spec.ctrl[0], spec.ctrl[3], p.ink(spec.col_a), p.ink(spec.col_b))
                } else {
                    (spec.ctrl[3], spec.ctrl[0], p.ink(spec.col_b), p.ink(spec.col_a))
                };
                painter.circle_filled(src_pt, 2.2_f32, src_c.gamma_multiply(0.92_f32));
                paint_right_arrowhead(
                    painter,
                    pos2(dst_pt.x - 0.5_f32, dst_pt.y),
                    5.0_f32,
                    2.1_f32,
                    dst_c.gamma_multiply(0.95_f32),
                );
                painter.circle_filled(hit_rect.center(), 3.0_f32, spec.blended.gamma_multiply(0.95_f32));
                if tooltips_allowed(ui, view) {
                    let label_a = model.label(arc.id_a);
                    let label_b = model.label(arc.id_b);
                    let mut tip = match arc.snippet.filter(|s| !s.trim().is_empty()) {
                        Some(snip) => format!(
                            "{label_a} ↔ {label_b} · {} exchanges\nLatest: \"{}\"",
                            arc.count,
                            clip(snip, 140)
                        ),
                        None => format!("{label_a} ↔ {label_b} · {} exchanges", arc.count),
                    };
                    if spec.has_clash {
                        if let Some(c) = detect_peer_clash(view, arc.id_a, arc.id_b) {
                            tip.push_str(&format!("\n≠ {c}"));
                        }
                    }
                    resp.on_hover_text(tip)
                } else {
                    resp
                }
            } else {
                resp
            };
            if resp.clicked() && arc.last_seq > 0 {
                *focus = Focus::Event(arc.last_seq);
            }
        }
        return;
    }

    let card_left = persona_order
        .iter()
        .map(|(_, r)| r.left())
        .fold(layout.col1.left() + super::COL_INSET_X, f32::min);
    // Guarantee pills remain >= 10px clear of left viewport edge AND clearly left of Col 1 cards
    let pill_min_x = (layout.gutter_x0 + PEER_GUTTER_LEFT_PAD)
        .max(ui.clip_rect().left() + PEER_GUTTER_LEFT_PAD);
    let pill_right_limit = (card_left - PEER_GUTTER_CARD_PAD).min(layout.col1.left() - 6.0_f32);
    let max_pill_w = (pill_right_limit - pill_min_x).max(0.0_f32);
    if max_pill_w < 24.0_f32 {
        return;
    }
    let opaque_canvas = Color32::from_rgb(p.canvas.r(), p.canvas.g(), p.canvas.b());

    // Priority Pass 0: Place illuminated active/live relay badges (`●A → ●B · N`)
    struct ActivePillPaint {
        rect: Rect,
        pill: DualDotPill,
        from_base: Color32,
        to_base: Color32,
        bright: bool,
        is_live: bool,
        phase: f64,
        bloom_dampen: f32,
        is_tea: bool,
        clash_pt: Option<Pos2>,
    }
    let mut active_pills_to_paint: Vec<ActivePillPaint> = Vec::with_capacity(active_pill_specs.len());
    for spec in &active_pill_specs {
        let arc = &arcs[spec.idx];
        let from_init = peer_initial(model, spec.relay.sender_id());
        let to_init = peer_initial(model, spec.relay.to_id());
        let is_live = spec.relay.is_live_intent();
        let count_lbl = if is_live {
            if arc.count <= 1 {
                "live".to_owned()
            } else {
                format!("{}·live", arc.count)
            }
        } else {
            arc.count.to_string()
        };
        let pill = shape_dual_dot_pill(
            ui,
            from_init,
            to_init,
            true,
            is_live,
            &count_lbl,
            max_pill_w,
            dark,
        );
        let pill_max_x = (pill_right_limit - pill.pill_w).max(pill_min_x);

        let chosen_rect = place_peer_pill_rect(
            spec.ctrl,
            pill.pill_w,
            pill.pill_h,
            pill_min_x,
            pill_max_x,
            layout.body_clip,
            &placed_pills,
        );
        if let Some(pill_rect) = chosen_rect {
            placed_pills.push(pill_rect);
            let pill_id = match spec.relay {
                ActivePeerRelay::Hottest { handoff, .. } => {
                    ui.id().with(("peer-hottest-pill", handoff.relay_id))
                }
                ActivePeerRelay::LiveIntent { from, to, .. } => {
                    ui.id().with(("peer-live-pill", *from, *to))
                }
            };
            let resp = ui
                .interact(pill_rect, pill_id, Sense::click())
                .on_hover_cursor(CursorIcon::PointingHand);
            let hovered = resp.hovered();
            let resp = if hovered {
                // Software-GL guard #4a: pill hover bloom skipped on software GL
                if !soft_gl {
                    let bloom_col = spec.from_col.lerp_to_gamma(spec.to_col, 0.5_f32);
                    paint_bezier_solid(
                        painter,
                        spec.ctrl,
                        Stroke::new(
                            spec.stroke_w + 4.0_f32,
                            bloom_col.gamma_multiply(0.24_f32 * spec.bloom_dampen),
                        ),
                    );
                }
                let (cs, ce) = if spec.relay.forward() {
                    (spec.from_col, spec.to_col)
                } else {
                    (spec.to_col, spec.from_col)
                };
                paint_gradient_bezier_ribbon(
                    painter,
                    spec.ctrl,
                    (spec.stroke_w + 0.6_f32).max(2.1_f32),
                    cs,
                    ce,
                    18,
                    soft_gl,
                );
                let (from_pt, to_pt) = if spec.relay.forward() {
                    (spec.ctrl[0], spec.ctrl[3])
                } else {
                    (spec.ctrl[3], spec.ctrl[0])
                };
                paint_origin_pearl(painter, from_pt, spec.from_col, 0.98_f32, dark);
                paint_right_arrowhead(
                    painter,
                    pos2(to_pt.x - 0.5_f32, to_pt.y),
                    6.0_f32,
                    2.5_f32,
                    spec.to_col,
                );
                if tooltips_allowed(ui, view) {
                    let mut tip = match spec.relay {
                        ActivePeerRelay::Hottest { handoff, .. } => {
                            format_handoff_tooltip(view, handoff)
                        }
                        ActivePeerRelay::LiveIntent {
                            from, to, snippet, ..
                        } => {
                            let fnm = model.label(from);
                            let tnm = model.label(to);
                            match snippet {
                                Some(s) => format!("{fnm} → {tnm} (composing live)\n{}", clip(s, 160)),
                                None => format!("{fnm} → {tnm} (composing live)"),
                            }
                        }
                    };
                    if spec.has_clash {
                        if let Some(c) = detect_peer_clash(view, arc.id_a, arc.id_b) {
                            tip.push_str(&format!("\n≠ {c}"));
                        }
                    }
                    resp.on_hover_text(tip)
                } else {
                    resp
                }
            } else {
                resp
            };
            if resp.clicked() {
                match spec.relay {
                    ActivePeerRelay::Hottest { handoff, .. } => {
                        actions.push(Action::InspectFlowRelay {
                            relay_id: handoff.relay_id,
                            expand: false,
                        });
                    }
                    ActivePeerRelay::LiveIntent { from, .. } => {
                        *focus = Focus::Persona((*from).to_owned());
                    }
                }
            }
            let clash_pt = if spec.has_clash {
                let c = pos2(pill_rect.right() + 6.0_f32, pill_rect.center().y);
                (c.x + 6.0_f32 <= pill_right_limit).then_some(c)
            } else {
                None
            };
            active_pills_to_paint.push(ActivePillPaint {
                rect: pill_rect,
                pill,
                from_base: spec.from_base,
                to_base: spec.to_base,
                bright: hovered || spec.endpoint_lit || is_live,
                is_live,
                phase: phase_for(spec.relay.sender_id()),
                bloom_dampen: spec.bloom_dampen,
                is_tea: spec.is_tea,
                clash_pt,
            });
        }
    }

    // Pass 1: Layout luminous resting pills (top-2 + focus-lit) permanently, while ghosted
    // historical arcs get subtle apex hit zones and reveal their chord + pill ONLY on hover!
    pill_specs.sort_by(|a, b| {
        b.luminous
            .cmp(&a.luminous)
            .then_with(|| arcs[b.idx].last_seq.cmp(&arcs[a.idx].last_seq))
            .then_with(|| arcs[b.idx].count.cmp(&arcs[a.idx].count))
    });
    struct RestingPillPaint {
        rect: Rect,
        pill: DualDotPill,
        col_a: Color32,
        col_b: Color32,
        blended: Color32,
        bright: bool,
        is_tea: bool,
        clash_pt: Option<Pos2>,
    }
    let mut pills_to_paint = Vec::with_capacity(pill_specs.len());
    for spec in pill_specs {
        let arc = &arcs[spec.idx];
        let init_a = peer_initial(model, arc.id_a);
        let init_b = peer_initial(model, arc.id_b);
        let count_lbl = arc.count.to_string();
        let pill = shape_dual_dot_pill(
            ui,
            init_a,
            init_b,
            false,
            false,
            &count_lbl,
            max_pill_w,
            dark,
        );
        let pill_max_x = (pill_right_limit - pill.pill_w).max(pill_min_x);

        let Some(pill_rect) = place_peer_pill_rect(
            spec.ctrl,
            pill.pill_w,
            pill.pill_h,
            pill_min_x,
            pill_max_x,
            layout.body_clip,
            &placed_pills,
        ) else {
            continue;
        };
        if spec.luminous {
            placed_pills.push(pill_rect);
        }

        let resp = ui
            .interact(
                pill_rect,
                ui.id().with(("peer-arc-pill", arc.id_a, arc.id_b)),
                Sense::click(),
            )
            .on_hover_cursor(CursorIcon::PointingHand);

        let hovered = resp.hovered();
        let resp = if hovered {
            let hover_w = 1.4_f32 + (arc.count as f32).ln().clamp(0.0_f32, 2.0_f32);
            if spec.is_invited {
                sample_bezier_into(spec.ctrl, 24, &mut dash_pts);
                painter.extend(Shape::dashed_line(
                    &dash_pts,
                    Stroke::new(hover_w, p.ink(p.amber).gamma_multiply(0.92_f32)),
                    4.5_f32,
                    3.5_f32,
                ));
            } else {
                paint_gradient_bezier_ribbon(
                    painter,
                    spec.ctrl,
                    hover_w,
                    p.ink(spec.col_a).gamma_multiply(0.90_f32),
                    p.ink(spec.col_b).gamma_multiply(0.90_f32),
                    16,
                    soft_gl,
                );
            }
            // Reveal single directional arrowhead at latest recipient + origin dot at sender on hover
            let (src_pt, dst_pt, src_c, dst_c) = if arc.dir_a_to_b {
                (spec.ctrl[0], spec.ctrl[3], p.ink(spec.col_a), p.ink(spec.col_b))
            } else {
                (spec.ctrl[3], spec.ctrl[0], p.ink(spec.col_b), p.ink(spec.col_a))
            };
            painter.circle_filled(src_pt, 2.4_f32, src_c.gamma_multiply(0.94_f32));
            paint_right_arrowhead(
                painter,
                pos2(dst_pt.x - 0.5_f32, dst_pt.y),
                5.4_f32,
                2.2_f32,
                dst_c.gamma_multiply(0.96_f32),
            );
            if tooltips_allowed(ui, view) {
                let label_a = model.label(arc.id_a);
                let label_b = model.label(arc.id_b);
                let mut tip = match arc.snippet.filter(|s| !s.trim().is_empty()) {
                    Some(snip) => format!(
                        "{label_a} ↔ {label_b} · {} exchanges\nLatest: \"{}\"",
                        arc.count,
                        clip(snip, 140)
                    ),
                    None => format!("{label_a} ↔ {label_b} · {} exchanges", arc.count),
                };
                if spec.has_clash {
                    if let Some(c) = detect_peer_clash(view, arc.id_a, arc.id_b) {
                        tip.push_str(&format!("\n≠ {c}"));
                    }
                }
                resp.on_hover_text(tip)
            } else {
                resp
            }
        } else {
            resp
        };
        if resp.clicked() && arc.last_seq > 0 {
            *focus = Focus::Event(arc.last_seq);
        }
        // Only paint permanent pills for top-2 luminous/focus-lit arcs OR hovered ghosted arcs!
        if spec.luminous || hovered {
            let clash_pt = if spec.has_clash {
                let c = pos2(pill_rect.right() + 6.0_f32, pill_rect.center().y);
                (c.x + 6.0_f32 <= pill_right_limit).then_some(c)
            } else {
                None
            };
            pills_to_paint.push(RestingPillPaint {
                rect: pill_rect,
                pill,
                col_a: spec.col_a,
                col_b: spec.col_b,
                blended: spec.blended,
                bright: spec.endpoint_lit || hovered,
                is_tea: spec.is_tea,
                clash_pt,
            });
        }
    }

    // Pass 2: Paint visible resting pills above arc strokes with opaque `p.canvas` knockout halo
    for rp in pills_to_paint {
        painter.rect_filled(rp.rect.expand(2.5_f32), CornerRadius::same(10), opaque_canvas);

        let pill_fill = if rp.bright {
            p.panel
                .lerp_to_gamma(rp.blended, if dark { 0.22_f32 } else { 0.13_f32 })
        } else if rp.is_tea {
            p.panel
                .lerp_to_gamma(p.amber, if dark { 0.09_f32 } else { 0.055_f32 })
        } else {
            p.panel.lerp_to_gamma(p.field, 0.5_f32)
        };
        let text_ink = if rp.bright {
            p.ink_on(rp.blended, pill_fill)
        } else {
            p.ink_on(p.muted, pill_fill)
        };
        let dot_a_ink = p.ink_on(rp.col_a, pill_fill);
        let dot_b_ink = p.ink_on(rp.col_b, pill_fill);

        painter.rect_filled(rp.rect, CornerRadius::same(8), pill_fill);
        painter.rect_stroke(
            rp.rect,
            CornerRadius::same(8),
            Stroke::new(
                if rp.bright { 1.0_f32 } else { 0.75_f32 },
                rp.blended.gamma_multiply(if rp.bright {
                    0.82_f32
                } else if dark {
                    0.34_f32
                } else {
                    0.44_f32
                }),
            ),
            StrokeKind::Inside,
        );
        paint_dual_dot_pill_contents(
            painter,
            rp.rect,
            &rp.pill,
            dot_a_ink,
            dot_b_ink,
            text_ink,
            None,
        );
        if let Some(cp) = rp.clash_pt {
            paint_clash_diamond(painter, cp, p, dark);
        }
    }

    // Pass 3: Paint active/live directional relay pills cleanly on top with opaque knockout + subtle halo
    for ap in active_pills_to_paint {
        painter.rect_filled(ap.rect.expand(2.5_f32), CornerRadius::same(11), opaque_canvas);

        // Software-GL guard #4b: outer tinted glow halo skipped on software GL & dampened when paused
        if !soft_gl {
            let halo_alpha = (if dark {
                if ap.bright { 0.22_f32 } else { 0.14_f32 }
            } else if ap.bright {
                0.15_f32
            } else {
                0.10_f32
            }) * ap.bloom_dampen;
            if halo_alpha > 0.01_f32 {
                let halo_tone = if ap.is_tea { p.amber } else { ap.from_base };
                painter.rect_filled(
                    ap.rect.expand(2.0_f32),
                    CornerRadius::same(11),
                    p.ink(halo_tone).gamma_multiply(halo_alpha),
                );
            }
        }

        let tone = if ap.is_tea { p.amber } else { ap.from_base };
        let pill_fill = if ap.bright {
            p.panel
                .lerp_to_gamma(tone, if dark { 0.26_f32 } else { 0.16_f32 })
        } else {
            widgets::dual_wash(p, dark, tone)
        };
        let text_ink = p.ink_on(tone, pill_fill);
        let dot_from_ink = p.ink_on(ap.from_base, pill_fill);
        let dot_to_ink = p.ink_on(ap.to_base, pill_fill);
        let border_col = if ap.bright {
            text_ink
        } else {
            widgets::dual_border(p, dark, tone)
        };
        painter.rect_filled(ap.rect, CornerRadius::same(9), pill_fill);
        painter.rect_stroke(
            ap.rect,
            CornerRadius::same(9),
            Stroke::new(1.2_f32, border_col),
            StrokeKind::Inside,
        );
        let live_pulse = ap.is_live.then(|| {
            if animating {
                design::organic_breath(time, 2.8_f64, ap.phase)
            } else {
                0.55_f32
            }
        });
        paint_dual_dot_pill_contents(
            painter,
            ap.rect,
            &ap.pill,
            dot_from_ink,
            dot_to_ink,
            text_ink,
            live_pulse,
        );
        if let Some(cp) = ap.clash_pt {
            paint_clash_diamond(painter, cp, p, dark);
        }
    }
}

pub(super) struct OutcomePort<'a> {
    pos: Pos2,
    persona_id: &'a str,
    work_id: &'a str,
    is_live: bool,
    lit: bool,
}

pub(super) struct WorkTerminalSocket<'a> {
    pub work_id: &'a str,
    pub pos: Pos2,
    pub tone: Color32,
    pub is_live: bool,
    pub lit: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StrandPosture {
    Active,
    Invited,
    Inactive,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LiveStrandPosture {
    /// Non-empty `live_reply` / `"Composing"` / `"Streaming response"` (or non-social task `Acting`).
    Speaking,
    /// Active `live_peer_target` / peer message without `live_reply`: energy flows through peer comet.
    AddressingPeer,
    /// Private inner reasoning (`ThinkingSelf`): no `live_reply`, no `live_peer_target`.
    ThinkingSelf,
}

fn classify_live_strand_posture(person: &PersonaNow, is_social: bool) -> LiveStrandPosture {
    let is_speaking = person
        .live_reply
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty())
        || matches!(
            person.active_phase_detail.as_deref(),
            Some("Composing" | "Streaming response")
        );
    if is_speaking {
        return LiveStrandPosture::Speaking;
    }
    let has_live_peer_target = person
        .live_peer_target
        .as_deref()
        .map(str::trim)
        .is_some_and(|t| !t.is_empty() && !t.eq_ignore_ascii_case("user") && t != "*")
        || person.live_kind == Some(LivePreviewKind::PeerMessage)
        || person.active_phase_detail.as_deref() == Some("To Peer")
        || person
            .live_peer_text
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
    if has_live_peer_target {
        return LiveStrandPosture::AddressingPeer;
    }
    if !is_social && person.state == NowState::Acting {
        return LiveStrandPosture::Speaking;
    }
    LiveStrandPosture::ThinkingSelf
}

/// Evenly distributed terminal socket Y along a Work / Evening Tea card vertical edge.
/// Fans strands vertically across `±22px` around `w_rect.center().y` (or slightly wider
/// when >4 strands land on a tall card), clamped comfortably inside visible card bounds.
fn distributed_socket_y(w_rect: Rect, idx: usize, count: usize) -> f32 {
    if count <= 1 || w_rect.height() < 26.0_f32 {
        return w_rect.center().y;
    }
    let max_safe_half = (w_rect.height() * 0.5_f32 - 14.0_f32).max(0.0_f32);
    let desired_half = 22.0_f32.max(((count.saturating_sub(1)) as f32) * 8.5_f32);
    let half_span = desired_half.min(max_safe_half);
    if half_span <= 1.0_f32 {
        return w_rect.center().y;
    }
    let frac = idx as f32 / (count - 1) as f32;
    w_rect.center().y + egui::lerp(-half_span..=half_span, frac)
}

/// Machined burnished-brass Work terminal socket eyelet.
fn paint_brass_terminal_socket(
    painter: &egui::Painter,
    pt: Pos2,
    core_col: Color32,
    engaged: bool,
    p: theme::Palette,
    dark: bool,
) {
    let brass = if dark {
        Color32::from_rgb(212, 166, 90)
    } else {
        p.ink(p.amber)
    };
    painter.circle_filled(pt, 4.0_f32, p.plinth);
    painter.circle_stroke(
        pt,
        3.3_f32,
        Stroke::new(
            if engaged { 1.25_f32 } else { 0.95_f32 },
            brass.gamma_multiply(if engaged { 0.95_f32 } else { 0.65_f32 }),
        ),
    );
    painter.circle_filled(pt, if engaged { 1.85_f32 } else { 1.45_f32 }, core_col);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_persona_work_strands<'a>(
    painter: &egui::Painter,
    view: &View<'a>,
    scoped_personas: &[&'a PersonaNow],
    persona_rects: &BTreeMap<&'a str, Rect>,
    work_rects: &BTreeMap<&'a str, Rect>,
    outcome_anchors: &BTreeMap<&'a str, Pos2>,
    outcome_ports: &mut Vec<OutcomePort<'a>>,
    work_left_sockets: &mut Vec<WorkTerminalSocket<'a>>,
    persona_has_outgoing: &mut HashSet<&'a str>,
    active_lit: &LitSet,
    focus: &Focus,
    time: f64,
    p: theme::Palette,
    dark: bool,
) {
    let model = view.model;
    let soft_gl = design::is_software_gl();
    let mut links: BTreeSet<(&'a str, &'a str)> = BTreeSet::new();

    // Derive visible `(persona_id, work_id)` strands directly from visible works + personas
    for &wid in work_rects.keys() {
        if let Some(work) = model.work(wid) {
            for m in &work.members {
                if persona_rects.contains_key(m.as_str()) {
                    links.insert((m.as_str(), wid));
                }
            }
            for m in &work.invited_members {
                if persona_rects.contains_key(m.as_str()) {
                    links.insert((m.as_str(), wid));
                }
            }
            for (m, _) in &work.declined_members {
                if persona_rects.contains_key(m.as_str()) {
                    links.insert((m.as_str(), wid));
                }
            }
        }
    }
    for person in scoped_personas {
        let pid = person.id.as_str();
        if !persona_rects.contains_key(pid) {
            continue;
        }
        if let Some(wid) = person.work.as_deref() {
            if work_rects.contains_key(wid) {
                links.insert((pid, wid));
            }
        }
        for wid in &person.works {
            if work_rects.contains_key(wid.as_str()) {
                links.insert((pid, wid.as_str()));
            }
        }
    }

    let scoped_by_id: BTreeMap<&'a str, &'a PersonaNow> = scoped_personas
        .iter()
        .map(|&pr| (pr.id.as_str(), pr))
        .collect();

    struct ResolvedStrand<'a> {
        layer: u8,
        pid: &'a str,
        wid: &'a str,
        posture: StrandPosture,
        outcome_target: Option<Pos2>,
    }

    let mut ordered: Vec<ResolvedStrand<'a>> = links
        .into_iter()
        .filter_map(|(pid, wid)| {
            let person = model
                .persona_in_work(pid, wid)
                .or_else(|| scoped_by_id.get(pid).copied());
            let work = model.work(wid);
            let state = person.map(|pr| pr.state);
            let is_member = work.is_some_and(|w| w.members.iter().any(|m| m.as_str() == pid));
            let is_invited =
                work.is_some_and(|w| w.invited_members.iter().any(|m| m.as_str() == pid));
            let is_declined = work
                .is_some_and(|w| w.declined_members.iter().any(|(m, _)| m.as_str() == pid));
            let primary_matches_work = person.is_some_and(|pr| pr.work.as_deref() == Some(wid));

            let is_stepping_in_live = person.is_some_and(|pr| {
                pr.state.is_live()
                    && (pr
                        .tool
                        .as_deref()
                        .is_some_and(|t| t.contains("peer.respond") || t.contains("invitation"))
                        || pr.active_phase_detail.as_deref().is_some_and(|d| {
                            d.eq_ignore_ascii_case("Considering invitation")
                                || d.to_ascii_lowercase().contains("invitation")
                        }))
            });

            let posture = if state == Some(NowState::Retired) {
                StrandPosture::Inactive
            } else if is_invited
                || (!is_member
                    && primary_matches_work
                    && (state == Some(NowState::Invited) || is_stepping_in_live))
            {
                StrandPosture::Invited
            } else if is_member
                && !(primary_matches_work
                    && matches!(state, Some(NowState::Declined | NowState::Departed)))
            {
                StrandPosture::Active
            } else if is_declined
                || matches!(state, Some(NowState::Declined | NowState::Departed))
            {
                StrandPosture::Inactive
            } else {
                StrandPosture::Active
            };

            let explicitly_focused = matches!(focus, Focus::Persona(fp) if fp.as_str() == pid)
                || matches!(focus, Focus::Work(fw) if fw.as_str() == wid);
            if posture == StrandPosture::Inactive && !explicitly_focused {
                return None;
            }

            let is_social_work = work.is_some_and(|w| w.is_social());
            let is_live_speaking = posture == StrandPosture::Active
                && person.is_some_and(|pr| {
                    pr.state.is_live()
                        && classify_live_strand_posture(pr, is_social_work)
                            == LiveStrandPosture::Speaking
                });
            let is_live_invited =
                posture == StrandPosture::Invited && person.is_some_and(|pr| pr.state.is_live());
            let both_lit = active_lit.has_persona(pid) && active_lit.has_work(wid);
            let is_peer_in_persona_focus =
                matches!(focus, Focus::Persona(fp) if fp.as_str() != pid);
            let layer = if posture == StrandPosture::Inactive {
                0
            } else if both_lit {
                if is_peer_in_persona_focus { 1 } else { 2 }
            } else if active_lit.is_empty() && (is_live_speaking || is_live_invited) {
                2
            } else if !active_lit.is_empty() {
                0
            } else {
                1
            };

            let outcome_target = if posture == StrandPosture::Active {
                person
                    .and_then(|pr| pr.active_outcome_id.as_deref())
                    .filter(|oref| model.outcome(oref).is_some_and(|o| o.work == wid))
                    .and_then(|oref| outcome_anchors.get(oref).copied())
            } else {
                None
            };

            Some(ResolvedStrand {
                layer,
                pid,
                wid,
                posture,
                outcome_target,
            })
        })
        .collect();

    // Assign vertically distributed left-edge sockets per Work card ordered by source persona Y
    // so multiple incoming Persona→Work strands fan across `w_rect.left()` (±22px) instead of pinching.
    let mut non_outcome_by_work: BTreeMap<&'a str, Vec<(&'a str, f32)>> = BTreeMap::new();
    for s in &ordered {
        if s.outcome_target.is_none() {
            if let Some(&p_rect) = persona_rects.get(s.pid) {
                non_outcome_by_work
                    .entry(s.wid)
                    .or_default()
                    .push((s.pid, p_rect.center().y));
            }
        }
    }
    let mut left_socket_pos: BTreeMap<(&'a str, &'a str), Pos2> = BTreeMap::new();
    for (wid, mut peers) in non_outcome_by_work {
        let Some(&w_rect) = work_rects.get(wid) else {
            continue;
        };
        peers.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(b.0)));
        let total = peers.len();
        for (slot, (pid, _)) in peers.into_iter().enumerate() {
            let y = distributed_socket_y(w_rect, slot, total);
            left_socket_pos.insert((pid, wid), pos2(w_rect.left(), y));
        }
    }

    ordered.sort_by_key(|s| s.layer);

    let mut dash_pts: Vec<Pos2> = Vec::new();
    for s in ordered {
        let Some(&p_rect) = persona_rects.get(s.pid) else {
            continue;
        };
        let Some(&w_rect) = work_rects.get(s.wid) else {
            continue;
        };
        persona_has_outgoing.insert(s.pid);
        let person = model
            .persona_in_work(s.pid, s.wid)
            .or_else(|| scoped_by_id.get(s.pid).copied());
        let is_social = model.work(s.wid).is_some_and(|w| w.is_social());
        let is_live =
            s.posture == StrandPosture::Active && person.is_some_and(|pr| pr.state.is_live());
        let live_posture = if is_live {
            person.map(|pr| classify_live_strand_posture(pr, is_social))
        } else {
            None
        };
        let is_live_speaking = live_posture == Some(LiveStrandPosture::Speaking);
        let is_live_invited =
            s.posture == StrandPosture::Invited && person.is_some_and(|pr| pr.state.is_live());
        let is_acting = s.posture == StrandPosture::Active
            && person.is_some_and(|pr| pr.state == NowState::Acting);
        let is_waiting = s.posture == StrandPosture::Active
            && person.is_some_and(|pr| pr.state == NowState::Waiting);
        let both_lit = active_lit.has_persona(s.pid) && active_lit.has_work(s.wid);
        let lit = active_lit.is_empty() || both_lit;

        let start = p_rect.right_center();
        let end = if let Some(pt) = s.outcome_target {
            outcome_ports.push(OutcomePort {
                pos: pt,
                persona_id: s.pid,
                work_id: s.wid,
                is_live,
                lit,
            });
            pt
        } else {
            let pt = left_socket_pos
                .get(&(s.pid, s.wid))
                .copied()
                .unwrap_or_else(|| w_rect.left_center());
            let socket_tone = match s.posture {
                StrandPosture::Invited => p.ink(p.amber),
                StrandPosture::Inactive => p.muted,
                StrandPosture::Active => {
                    let base = p.ink(view.color(s.pid));
                    match live_posture {
                        Some(LiveStrandPosture::Speaking) => base.lerp_to_gamma(
                            p.ink(if is_social { p.amber } else { TEAL }),
                            0.40_f32,
                        ),
                        Some(LiveStrandPosture::ThinkingSelf) => {
                            base.lerp_to_gamma(p.ink(p.purple), 0.25_f32)
                        }
                        Some(LiveStrandPosture::AddressingPeer) => {
                            if is_social {
                                base.lerp_to_gamma(p.ink(p.amber), 0.18_f32)
                            } else {
                                base
                            }
                        }
                        None if is_social => base.lerp_to_gamma(p.ink(p.amber), 0.28_f32),
                        None => base,
                    }
                }
            };
            work_left_sockets.push(WorkTerminalSocket {
                work_id: s.wid,
                pos: pt,
                tone: socket_tone,
                is_live: is_live_speaking || is_live_invited,
                lit,
            });
            pt
        };

        let dx = (end.x - start.x) * 0.48_f32;
        let ctrl = [start, pos2(start.x + dx, start.y), pos2(end.x - dx, end.y), end];

        match s.posture {
            StrandPosture::Invited => {
                // Pending or live SteppingIn doorway: unmistakable dashed golden strand
                let strand_col = p.ink(p.amber);
                let (width, alpha) = match s.layer {
                    2 => (1.9_f32, 0.92_f32),
                    0 => (1.0_f32, if dark { 0.16_f32 } else { 0.24_f32 }),
                    _ => (1.45_f32, if dark { 0.72_f32 } else { 0.78_f32 }),
                };
                if is_live_invited && s.layer == 2 && !soft_gl {
                    paint_bezier_solid(
                        painter,
                        ctrl,
                        Stroke::new(width + 2.8_f32, strand_col.gamma_multiply(0.14_f32)),
                    );
                }
                let stroke = Stroke::new(width, strand_col.gamma_multiply(alpha));
                sample_bezier_into(ctrl, 24, &mut dash_pts);
                painter.extend(Shape::dashed_line(&dash_pts, stroke, 5.0_f32, 3.5_f32));
            }
            StrandPosture::Inactive => {
                let alpha = if dark { 0.32_f32 } else { 0.42_f32 };
                let stroke = Stroke::new(1.0_f32, p.muted.gamma_multiply(alpha));
                sample_bezier_into(ctrl, 24, &mut dash_pts);
                painter.extend(Shape::dashed_line(&dash_pts, stroke, 2.5_f32, 4.0_f32));
            }
            StrandPosture::Active => {
                let base_col = p.ink(view.color(s.pid));
                let (start_hue, terminal_hue, strand_col) = match live_posture {
                    Some(LiveStrandPosture::Speaking) => {
                        let term = p.ink(if is_social { p.amber } else { TEAL });
                        let mid = base_col.lerp_to_gamma(term, 0.40_f32);
                        (base_col, term, mid)
                    }
                    Some(LiveStrandPosture::ThinkingSelf) => {
                        let calm_amethyst = p.ink(p.purple);
                        let s_col = base_col.lerp_to_gamma(calm_amethyst, 0.28_f32);
                        let t_col = if is_social {
                            p.ink(p.amber).lerp_to_gamma(calm_amethyst, 0.35_f32)
                        } else {
                            calm_amethyst
                        };
                        (s_col, t_col, s_col.lerp_to_gamma(t_col, 0.45_f32))
                    }
                    Some(LiveStrandPosture::AddressingPeer) => {
                        let term = if is_social { p.ink(p.amber) } else { base_col };
                        let mid = base_col.lerp_to_gamma(term, 0.25_f32);
                        (base_col, term, mid)
                    }
                    None => {
                        let term = if is_social { p.ink(p.amber) } else { base_col };
                        let mid = if is_social {
                            base_col.lerp_to_gamma(p.ink(p.amber), 0.28_f32)
                        } else {
                            base_col
                        };
                        (base_col, term, mid)
                    }
                };

                let (width, alpha) = match live_posture {
                    Some(LiveStrandPosture::Speaking) => match s.layer {
                        2 => (2.15_f32, 0.92_f32),
                        0 => (1.0_f32, if dark { 0.12_f32 } else { 0.20_f32 }),
                        _ => (1.5_f32, if dark { 0.62_f32 } else { 0.70_f32 }),
                    },
                    Some(LiveStrandPosture::ThinkingSelf) => match s.layer {
                        2 => (1.65_f32, 0.84_f32),
                        0 => (0.95_f32, if dark { 0.12_f32 } else { 0.18_f32 }),
                        _ => (1.35_f32, if dark { 0.48_f32 } else { 0.56_f32 }),
                    },
                    Some(LiveStrandPosture::AddressingPeer) => match s.layer {
                        2 => (1.55_f32, 0.78_f32),
                        0 => (0.9_f32, if dark { 0.10_f32 } else { 0.16_f32 }),
                        _ => (1.1_f32, if dark { 0.30_f32 } else { 0.40_f32 }),
                    },
                    None => match s.layer {
                        2 => (2.0_f32, 0.88_f32),
                        0 => (1.0_f32, if dark { 0.12_f32 } else { 0.20_f32 }),
                        _ => (1.3_f32, if dark { 0.48_f32 } else { 0.56_f32 }),
                    },
                };

                let is_selected_strand = *focus != Focus::None && both_lit;
                let show_under_glow =
                    s.layer == 2 && (is_selected_strand || (is_live_speaking && !soft_gl));
                if show_under_glow && !soft_gl {
                    paint_bezier_solid(
                        painter,
                        ctrl,
                        Stroke::new(width + 3.0_f32, strand_col.gamma_multiply(0.16_f32)),
                    );
                }

                let stroke = Stroke::new(width, strand_col.gamma_multiply(alpha));
                if is_waiting && !both_lit && s.layer != 0 {
                    sample_bezier_into(ctrl, 22, &mut dash_pts);
                    painter.extend(Shape::dashed_line(&dash_pts, stroke, 4.5_f32, 3.5_f32));
                } else {
                    paint_gradient_bezier_ribbon(
                        painter,
                        ctrl,
                        width,
                        start_hue.gamma_multiply(alpha),
                        terminal_hue.gamma_multiply(alpha),
                        16,
                        soft_gl,
                    );
                }

                // Kinetic tapered comet packets ONLY for `Speaking` (or non-social task `Acting`):
                // `ThinkingSelf` stays calm and quiet; `AddressingPeer` channels energy through
                // its bold peer comet rather than firing competing Hearth comets.
                if is_live_speaking && s.layer != 0 {
                    let streaming = person.is_some_and(|pr| {
                        pr.stream_bytes > 0 || pr.live_draft.is_some() || pr.live_reply.is_some()
                    });
                    let speed = if is_acting {
                        0.58_f64
                    } else if streaming {
                        0.52_f64
                    } else {
                        0.42_f64
                    };
                    let phase = phase_for(s.pid);
                    let lead_cycle = ((time * speed + phase) % 1.24_f64) as f32;
                    paint_bezier_comet(
                        painter,
                        ctrl,
                        start_hue,
                        terminal_hue,
                        lead_cycle,
                        true,
                        0.20_f32,
                        1.0_f32,
                        soft_gl,
                        dark,
                    );
                    if streaming || is_acting {
                        let echo_cycle = ((time * speed + phase + 0.62_f64) % 1.24_f64) as f32;
                        paint_bezier_comet(
                            painter,
                            ctrl,
                            start_hue,
                            terminal_hue,
                            echo_cycle,
                            true,
                            0.16_f32,
                            0.68_f32,
                            soft_gl,
                            dark,
                        );
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_work_delivery_strands<'a>(
    painter: &egui::Painter,
    view: &View<'a>,
    work_rects: &BTreeMap<&'a str, Rect>,
    delivery_rects: &[(&'a str, &'a str, &'a str, Rect)],
    work_right_sockets: &mut Vec<WorkTerminalSocket<'a>>,
    active_lit: &LitSet,
    focus: &Focus,
    p: theme::Palette,
    dark: bool,
) {
    // Group visible deliveries by work and sort vertically so right-edge sockets never pinch or cross.
    let mut by_work: BTreeMap<&'a str, Vec<usize>> = BTreeMap::new();
    for (i, &(_, wid, _, _)) in delivery_rects.iter().enumerate() {
        if work_rects.contains_key(wid) {
            by_work.entry(wid).or_default().push(i);
        }
    }
    let mut start_pos: BTreeMap<usize, Pos2> = BTreeMap::new();
    for (wid, mut indices) in by_work {
        let w_rect = work_rects[wid];
        indices.sort_by(|&a, &b| {
            delivery_rects[a]
                .3
                .center()
                .y
                .total_cmp(&delivery_rects[b].3.center().y)
        });
        let total = indices.len();
        for (slot, i) in indices.into_iter().enumerate() {
            start_pos.insert(i, pos2(w_rect.right(), distributed_socket_y(w_rect, slot, total)));
        }
    }

    let mut ordered: Vec<(u8, usize)> = delivery_rects
        .iter()
        .enumerate()
        .map(|(i, &(d_ref, _, _, _))| {
            let d_lit = active_lit.has_delivery(d_ref);
            let layer = if !active_lit.is_empty() && d_lit {
                2
            } else if !active_lit.is_empty() {
                0
            } else {
                1
            };
            (layer, i)
        })
        .collect();
    ordered.sort_by_key(|&(layer, _)| layer);

    let soft_gl = design::is_software_gl();
    let has_focus = *focus != Focus::None;
    for (layer, i) in ordered {
        let (d_ref, wid, owner_id, d_rect) = delivery_rects[i];
        let Some(&w_rect) = work_rects.get(wid) else {
            continue;
        };
        let start = start_pos
            .get(&i)
            .copied()
            .unwrap_or_else(|| w_rect.right_center());
        let end = d_rect.left_center();
        let dx = (end.x - start.x) * 0.48_f32;
        let ctrl = [start, pos2(start.x + dx, start.y), pos2(end.x - dx, end.y), end];

        let owner_ink = if owner_id.is_empty() {
            p.muted
        } else {
            p.ink(view.color(owner_id))
        };
        let lit = active_lit.is_empty() || active_lit.has_delivery(d_ref);
        work_right_sockets.push(WorkTerminalSocket {
            work_id: wid,
            pos: start,
            tone: owner_ink,
            is_live: false,
            lit,
        });

        match layer {
            2 => {
                if !soft_gl && has_focus {
                    paint_bezier_solid(
                        painter,
                        ctrl,
                        Stroke::new(4.6_f32, owner_ink.gamma_multiply(0.15_f32)),
                    );
                }
                paint_gradient_bezier_ribbon(
                    painter,
                    ctrl,
                    2.0_f32,
                    p.ink(p.blue).lerp_to_gamma(owner_ink, 0.5_f32).gamma_multiply(0.86_f32),
                    owner_ink.gamma_multiply(0.90_f32),
                    16,
                    soft_gl,
                );
            }
            0 => {
                let alpha = if dark { 0.10_f32 } else { 0.18_f32 };
                paint_bezier_solid(
                    painter,
                    ctrl,
                    Stroke::new(0.9_f32, owner_ink.gamma_multiply(alpha)),
                );
            }
            _ => {
                let alpha = if dark { 0.34_f32 } else { 0.44_f32 };
                paint_gradient_bezier_ribbon(
                    painter,
                    ctrl,
                    1.2_f32,
                    p.ink(p.blue).lerp_to_gamma(owner_ink, 0.55_f32).gamma_multiply(alpha),
                    owner_ink.gamma_multiply(alpha),
                    14,
                    soft_gl,
                );
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SocialExchangeLivePosture {
    Speaking,
    SteppingIn,
    AddressingPeer,
    ThinkingSelf,
}

/// Posture-aware Bezier speaker threads connecting Col 2 Evening Tea Hearth card's
/// right edge to Col 3 Room Exchanges (and live presence cards pinned at the top).
#[allow(clippy::too_many_arguments)]
pub(super) fn paint_social_exchange_strands<'a>(
    painter: &egui::Painter,
    view: &View<'a>,
    work_rects: &BTreeMap<&'a str, Rect>,
    social_exchange_rects: &[(&'a str, &'a str, i64, Rect)],
    work_right_sockets: &mut Vec<WorkTerminalSocket<'a>>,
    active_lit: &LitSet,
    time: f64,
    animating: bool,
    p: theme::Palette,
    dark: bool,
) {
    if social_exchange_rects.is_empty() {
        return;
    }
    let soft_gl = design::is_software_gl();
    let mut by_work: BTreeMap<&'a str, Vec<usize>> = BTreeMap::new();
    for (i, &(wid, _, _, _)) in social_exchange_rects.iter().enumerate() {
        if work_rects.contains_key(wid) {
            by_work.entry(wid).or_default().push(i);
        }
    }
    let mut dash_pts: Vec<Pos2> = Vec::new();
    for (wid, mut indices) in by_work {
        let w_rect = work_rects[wid];
        let work = view.model.work(wid);
        let is_social = work.is_none_or(|w| w.is_social());
        indices.sort_by(|&a, &b| {
            social_exchange_rects[a]
                .3
                .center()
                .y
                .total_cmp(&social_exchange_rects[b].3.center().y)
        });
        let total = indices.len();
        for (slot, i) in indices.into_iter().enumerate() {
            let (_, actor_id, seq, card_rect) = social_exchange_rects[i];
            let is_live_card = seq < 0;
            let is_top_filament = slot == 0;
            let start = pos2(w_rect.right(), distributed_socket_y(w_rect, slot, total));
            let end = card_rect.left_center();
            let dx = (end.x - start.x) * 0.48_f32;
            let ctrl = [start, pos2(start.x + dx, start.y), pos2(end.x - dx, end.y), end];

            let person = if is_live_card {
                view.model
                    .persona_in_work(actor_id, wid)
                    .or_else(|| view.model.persona(actor_id))
            } else {
                None
            };
            let live_posture = if is_live_card {
                let is_stepping_in = work
                    .is_some_and(|w| w.invited_members.iter().any(|m| m.as_str() == actor_id))
                    || person.is_some_and(|pr| {
                        pr.state == NowState::Invited
                            || pr
                                .tool
                                .as_deref()
                                .is_some_and(|t| {
                                    t.contains("peer.respond") || t.contains("invitation")
                                })
                            || pr.active_phase_detail.as_deref().is_some_and(|d| {
                                d.eq_ignore_ascii_case("Considering invitation")
                                    || d.to_ascii_lowercase().contains("invitation")
                            })
                    });
                if is_stepping_in {
                    Some(SocialExchangeLivePosture::SteppingIn)
                } else {
                    Some(
                        match person.map(|pr| classify_live_strand_posture(pr, is_social)) {
                            Some(LiveStrandPosture::Speaking) => {
                                SocialExchangeLivePosture::Speaking
                            }
                            Some(LiveStrandPosture::AddressingPeer) => {
                                SocialExchangeLivePosture::AddressingPeer
                            }
                            Some(LiveStrandPosture::ThinkingSelf) | None => {
                                SocialExchangeLivePosture::ThinkingSelf
                            }
                        },
                    )
                }
            } else {
                None
            };

            let speaker_col = if view.model.persona(actor_id).is_some() {
                p.ink(view.color(actor_id))
            } else if actor_id.eq_ignore_ascii_case("user") {
                p.ink(p.teal)
            } else {
                p.ink(p.amber)
            };
            let brass_start = p.ink(p.amber);
            let lit = active_lit.is_empty()
                || active_lit.has_persona(actor_id)
                || active_lit.has_work(wid);

            match live_posture {
                Some(SocialExchangeLivePosture::Speaking) => {
                    let alpha = if !lit {
                        if dark { 0.14_f32 } else { 0.20_f32 }
                    } else {
                        0.90_f32
                    };
                    if !soft_gl && lit {
                        paint_bezier_solid(
                            painter,
                            ctrl,
                            Stroke::new(
                                4.8_f32,
                                brass_start
                                    .lerp_to_gamma(speaker_col, 0.5_f32)
                                    .gamma_multiply(0.18_f32),
                            ),
                        );
                    }
                    paint_gradient_bezier_ribbon(
                        painter,
                        ctrl,
                        1.85_f32,
                        brass_start.gamma_multiply(alpha),
                        speaker_col.gamma_multiply(alpha),
                        16,
                        soft_gl,
                    );
                    if animating && lit {
                        let cycle_t =
                            ((time * 0.46_f64 + phase_for(actor_id)) % 1.24_f64) as f32;
                        paint_bezier_comet(
                            painter,
                            ctrl,
                            brass_start,
                            speaker_col,
                            cycle_t,
                            true,
                            0.22_f32,
                            0.95_f32,
                            soft_gl,
                            dark,
                        );
                    }
                    work_right_sockets.push(WorkTerminalSocket {
                        work_id: wid,
                        pos: start,
                        tone: speaker_col,
                        is_live: true,
                        lit,
                    });
                }
                Some(SocialExchangeLivePosture::SteppingIn) => {
                    // Dashed golden doorway filament (matches Col 1 -> Col 2 Invited strand; NO comet)
                    let doorway_col = p.ink(p.amber);
                    let (width, alpha) = if !lit {
                        (1.0_f32, if dark { 0.14_f32 } else { 0.22_f32 })
                    } else {
                        (1.5_f32, if dark { 0.76_f32 } else { 0.82_f32 })
                    };
                    if !soft_gl && lit {
                        paint_bezier_solid(
                            painter,
                            ctrl,
                            Stroke::new(width + 2.4_f32, doorway_col.gamma_multiply(0.12_f32)),
                        );
                    }
                    sample_bezier_into(ctrl, 24, &mut dash_pts);
                    painter.extend(Shape::dashed_line(
                        &dash_pts,
                        Stroke::new(width, doorway_col.gamma_multiply(alpha)),
                        5.0_f32,
                        3.5_f32,
                    ));
                    work_right_sockets.push(WorkTerminalSocket {
                        work_id: wid,
                        pos: start,
                        tone: doorway_col,
                        is_live: true,
                        lit,
                    });
                }
                Some(SocialExchangeLivePosture::ThinkingSelf) => {
                    // Quiet calm amethyst-tinted thin filament (NO comet, NO brass output glow)
                    let calm_amethyst = p.ink(p.purple);
                    let start_col = calm_amethyst.lerp_to_gamma(brass_start, 0.22_f32);
                    let end_col = calm_amethyst.lerp_to_gamma(speaker_col, 0.28_f32);
                    let alpha = if !lit {
                        if dark { 0.12_f32 } else { 0.18_f32 }
                    } else if dark {
                        0.36_f32
                    } else {
                        0.44_f32
                    };
                    paint_gradient_bezier_ribbon(
                        painter,
                        ctrl,
                        1.15_f32,
                        start_col.gamma_multiply(alpha),
                        end_col.gamma_multiply(alpha),
                        14,
                        soft_gl,
                    );
                    work_right_sockets.push(WorkTerminalSocket {
                        work_id: wid,
                        pos: start,
                        tone: end_col,
                        is_live: false,
                        lit,
                    });
                }
                Some(SocialExchangeLivePosture::AddressingPeer) => {
                    // Restrained secondary filament (muted speaker/target tint; NO comet, NO brass glow)
                    let target_col = person
                        .and_then(|pr| pr.live_peer_target.as_deref())
                        .map(str::trim)
                        .filter(|t| !t.is_empty() && !t.eq_ignore_ascii_case("user") && *t != "*")
                        .map(|tgt| {
                            if view.model.persona(tgt).is_some() {
                                p.ink(view.color(tgt))
                            } else if let Some(other) = view.model.personas.iter().find(|other| {
                                other.id.as_str() != actor_id
                                    && other.label.eq_ignore_ascii_case(tgt)
                            }) {
                                p.ink(view.color(&other.id))
                            } else {
                                p.ink(view.color(tgt))
                            }
                        });
                    let end_col = target_col
                        .map_or(speaker_col, |tc| speaker_col.lerp_to_gamma(tc, 0.50_f32));
                    let start_col = speaker_col.lerp_to_gamma(brass_start, 0.20_f32);
                    let alpha = if !lit {
                        if dark { 0.12_f32 } else { 0.18_f32 }
                    } else if dark {
                        0.34_f32
                    } else {
                        0.42_f32
                    };
                    paint_gradient_bezier_ribbon(
                        painter,
                        ctrl,
                        1.15_f32,
                        start_col.gamma_multiply(alpha),
                        end_col.gamma_multiply(alpha),
                        14,
                        soft_gl,
                    );
                    work_right_sockets.push(WorkTerminalSocket {
                        work_id: wid,
                        pos: start,
                        tone: end_col,
                        is_live: false,
                        lit,
                    });
                }
                None => {
                    let alpha = if !lit {
                        if dark { 0.14_f32 } else { 0.20_f32 }
                    } else if is_top_filament {
                        if dark { 0.68_f32 } else { 0.72_f32 }
                    } else if !active_lit.is_empty() {
                        0.76_f32
                    } else if dark {
                        0.38_f32
                    } else {
                        0.46_f32
                    };
                    // Subtle luminous output glow ONLY on the primary Hearth -> historical top filament
                    if !soft_gl && lit && is_top_filament {
                        paint_bezier_solid(
                            painter,
                            ctrl,
                            Stroke::new(
                                3.8_f32,
                                brass_start
                                    .lerp_to_gamma(speaker_col, 0.5_f32)
                                    .gamma_multiply(0.12_f32),
                            ),
                        );
                    }
                    paint_gradient_bezier_ribbon(
                        painter,
                        ctrl,
                        if is_top_filament { 1.55_f32 } else { 1.20_f32 },
                        brass_start.gamma_multiply(alpha),
                        speaker_col.gamma_multiply(alpha),
                        16,
                        soft_gl,
                    );
                    work_right_sockets.push(WorkTerminalSocket {
                        work_id: wid,
                        pos: start,
                        tone: speaker_col,
                        is_live: is_top_filament,
                        lit,
                    });
                }
            }
        }
    }
}

fn paint_socket_port(
    painter: &egui::Painter,
    pt: Pos2,
    radius: f32,
    color: Color32,
    engaged: bool,
) {
    let r = if engaged {
        radius
    } else {
        (radius - 0.4_f32).max(2.0_f32)
    };
    painter.circle_filled(pt, r, color);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_anchor_ports(
    painter: &egui::Painter,
    view: &View,
    scoped_personas: &[&PersonaNow],
    persona_rects: &BTreeMap<&str, Rect>,
    persona_has_outgoing: &HashSet<&str>,
    work_rects: &BTreeMap<&str, Rect>,
    outcome_ports: &[OutcomePort<'_>],
    work_left_sockets: &[WorkTerminalSocket<'_>],
    work_right_sockets: &[WorkTerminalSocket<'_>],
    delivery_rects: &[(&str, &str, &str, Rect)],
    social_exchange_rects: &[(&str, &str, i64, Rect)],
    active_lit: &LitSet,
    p: theme::Palette,
    dark: bool,
) {
    let dimmed_alpha = if dark { 0.35_f32 } else { 0.55_f32 };
    let scoped_by_id: BTreeMap<&str, &PersonaNow> = scoped_personas
        .iter()
        .map(|&pr| (pr.id.as_str(), pr))
        .collect();

    // Persona right-edge junction dots — drawn ONLY when an outgoing strand exists
    for (&pid, rect) in persona_rects {
        if !persona_has_outgoing.contains(pid) {
            continue;
        }
        let person = scoped_by_id.get(pid).copied();
        let is_live = person.is_some_and(|pr| pr.state.is_live());
        let is_member_in_visible_work = work_rects.keys().any(|&wid| {
            view.model
                .work(wid)
                .is_some_and(|w| w.members.iter().any(|m| m.as_str() == pid))
        });
        let is_invited_in_visible_work = work_rects.keys().any(|&wid| {
            view.model
                .work(wid)
                .is_some_and(|w| w.invited_members.iter().any(|m| m.as_str() == pid))
        });
        let primary_is_invited = person
            .and_then(|pr| pr.work.as_deref())
            .filter(|wid| work_rects.contains_key(wid))
            .and_then(|wid| view.model.work(wid))
            .is_some_and(|w| {
                w.invited_members.iter().any(|m| m.as_str() == pid)
                    && !w.members.iter().any(|m| m.as_str() == pid)
            });
        let is_invited = person.is_some_and(|pr| pr.state == NowState::Invited)
            || primary_is_invited
            || (is_invited_in_visible_work && !is_member_in_visible_work)
            || person.is_some_and(|pr| {
                pr.state.is_live()
                    && (pr
                        .tool
                        .as_deref()
                        .is_some_and(|t| t.contains("peer.respond") || t.contains("invitation"))
                        || pr.active_phase_detail.as_deref().is_some_and(|d| {
                            d.eq_ignore_ascii_case("Considering invitation")
                                || d.to_ascii_lowercase().contains("invitation")
                        }))
            });
        let is_inactive = person.is_some_and(|pr| {
            matches!(
                pr.state,
                NowState::Declined | NowState::Departed | NowState::Retired
            )
        });
        let lit = active_lit.is_empty() || active_lit.has_persona(pid);
        let col = if is_invited {
            p.ink(p.amber)
        } else if is_inactive {
            p.muted
        } else {
            p.ink(view.color(pid))
        };
        let dot_col = if !lit || is_inactive {
            p.border.gamma_multiply(dimmed_alpha)
        } else if is_live || is_invited || !active_lit.is_empty() {
            col
        } else {
            p.border.lerp_to_gamma(col, 0.62_f32)
        };
        paint_socket_port(
            painter,
            rect.right_center(),
            3.0_f32,
            dot_col,
            lit && (is_live || !active_lit.is_empty()) && !is_inactive,
        );
    }

    // Distributed burnished-brass Work terminal sockets on BOTH left and right Work edges
    for socket_list in [work_left_sockets, work_right_sockets] {
        let mut dedup: BTreeMap<(&str, i32, i32), &WorkTerminalSocket<'_>> = BTreeMap::new();
        for sock in socket_list {
            let key = (
                sock.work_id,
                sock.pos.x.round() as i32,
                (sock.pos.y / 3.0_f32).round() as i32,
            );
            dedup
                .entry(key)
                .and_modify(|existing| {
                    if (sock.lit, sock.is_live) > (existing.lit, existing.is_live) {
                        *existing = sock;
                    }
                })
                .or_insert(sock);
        }
        for sock in dedup.into_values() {
            let core_col = if !sock.lit {
                p.border.gamma_multiply(dimmed_alpha)
            } else {
                sock.tone
            };
            paint_brass_terminal_socket(
                painter,
                sock.pos,
                core_col,
                sock.lit && (sock.is_live || !active_lit.is_empty()),
                p,
                dark,
            );
        }
    }

    // Outcome-targeted left-edge junction dots (deduplicated per row Y, prioritizing live/lit)
    let mut painted_outcome_rows: BTreeMap<(&str, i32), &OutcomePort<'_>> = BTreeMap::new();
    for port in outcome_ports {
        let key = (port.work_id, port.pos.y.round() as i32);
        painted_outcome_rows
            .entry(key)
            .and_modify(|existing| {
                if (port.lit, port.is_live) > (existing.lit, existing.is_live) {
                    *existing = port;
                }
            })
            .or_insert(port);
    }
    for port in painted_outcome_rows.into_values() {
        let col = p.ink(view.color(port.persona_id));
        let dot_col = if !port.lit {
            p.border.gamma_multiply(dimmed_alpha)
        } else if port.is_live {
            col.lerp_to_gamma(p.ink(TEAL), 0.35_f32)
        } else if !active_lit.is_empty() {
            col
        } else {
            p.border.lerp_to_gamma(col, 0.65_f32)
        };
        paint_socket_port(
            painter,
            port.pos,
            2.7_f32,
            dot_col,
            port.lit && (port.is_live || !active_lit.is_empty()),
        );
    }

    // Delivery left-edge junction dots tinted in owner color (only when connected to a visible work)
    for &(d_ref, d_wid, owner_id, rect) in delivery_rects {
        if !work_rects.contains_key(d_wid) {
            continue;
        }
        let lit = active_lit.is_empty() || active_lit.has_delivery(d_ref);
        let col = if owner_id.is_empty() {
            p.muted
        } else {
            p.ink(view.color(owner_id))
        };
        let dot_col = if lit {
            col.gamma_multiply(if active_lit.is_empty() { 0.80_f32 } else { 0.96_f32 })
        } else {
            p.border.gamma_multiply(dimmed_alpha)
        };
        paint_socket_port(
            painter,
            rect.left_center(),
            2.8_f32,
            dot_col,
            lit && !active_lit.is_empty(),
        );
    }

    // Room Exchange left-edge speaker junction dots (only when connected to a visible Evening Tea Hearth)
    for &(e_wid, actor_id, seq, rect) in social_exchange_rects {
        if !work_rects.contains_key(e_wid) {
            continue;
        }
        let is_live = seq < 0;
        let lit = active_lit.is_empty()
            || active_lit.has_persona(actor_id)
            || active_lit.has_work(e_wid);
        let col = if view.model.persona(actor_id).is_some() {
            p.ink(view.color(actor_id))
        } else if actor_id.eq_ignore_ascii_case("user") {
            p.ink(p.teal)
        } else {
            p.ink(p.amber)
        };
        let dot_col = if lit {
            col.gamma_multiply(if is_live || !active_lit.is_empty() {
                0.94_f32
            } else {
                0.78_f32
            })
        } else {
            p.border.gamma_multiply(dimmed_alpha)
        };
        paint_socket_port(
            painter,
            rect.left_center(),
            if is_live { 3.0_f32 } else { 2.5_f32 },
            dot_col,
            lit && (is_live || !active_lit.is_empty()),
        );
    }
}

fn paint_bezier_solid(painter: &egui::Painter, ctrl: [Pos2; 4], stroke: Stroke) {
    if !bezier_is_finite(ctrl) {
        return;
    }
    painter.add(egui::epaint::CubicBezierShape::from_points_stroke(
        ctrl,
        false,
        Color32::TRANSPARENT,
        stroke,
    ));
}

pub(super) fn phase_for(id: &str) -> f64 {
    let mut h = 0u64;
    for b in id.bytes() {
        h = h.wrapping_mul(31).wrapping_add(u64::from(b));
    }
    (h % 1000) as f64 / 1000.0_f64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bezier_is_finite_rejects_nan_and_infinity() {
        let valid = [
            pos2(0.0, 0.0),
            pos2(10.0, 20.0),
            pos2(30.0, 40.0),
            pos2(50.0, 60.0),
        ];
        assert!(bezier_is_finite(valid));

        let with_nan = [
            pos2(0.0, 0.0),
            pos2(f32::NAN, 20.0),
            pos2(30.0, 40.0),
            pos2(50.0, 60.0),
        ];
        assert!(!bezier_is_finite(with_nan));

        let with_inf = [
            pos2(0.0, 0.0),
            pos2(10.0, 20.0),
            pos2(30.0, f32::INFINITY),
            pos2(50.0, 60.0),
        ];
        assert!(!bezier_is_finite(with_inf));

        let with_neg_inf = [
            pos2(f32::NEG_INFINITY, 0.0),
            pos2(10.0, 20.0),
            pos2(30.0, 40.0),
            pos2(50.0, 60.0),
        ];
        assert!(!bezier_is_finite(with_neg_inf));
    }

    #[test]
    fn place_peer_pill_rect_guards_non_finite_bezier() {
        let clip = Rect::from_min_max(pos2(0.0, 0.0), pos2(400.0, 400.0));
        let nan_ctrl = [
            pos2(100.0, 20.0),
            pos2(f32::NAN, 20.0),
            pos2(40.0, 120.0),
            pos2(100.0, 120.0),
        ];
        assert!(place_peer_pill_rect(nan_ctrl, 48.0, 16.0, 8.0, 100.0, clip, &[]).is_none());

        let valid_ctrl = [
            pos2(100.0, 40.0),
            pos2(40.0, 40.0),
            pos2(40.0, 140.0),
            pos2(100.0, 140.0),
        ];
        let placed = place_peer_pill_rect(valid_ctrl, 48.0, 16.0, 8.0, 100.0, clip, &[]);
        assert!(placed.is_some());
    }
}
