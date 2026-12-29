//! Enhancement B: In-Place Visual Delta Stage, revision helpers, file chips,
//! provenance source strip, filmstrip scrubber, and empty delta surface.
use super::super::super::widgets;
use super::super::{
    clock,
    model::{clip, DeliveryNode, Node, PersonaNow},
    stream::{paint_hscroll_overflow_controls, HScrollOverflowSpec, StreamMonitorState},
    Actions, Focus, View,
};
use super::{
    edges::paint_peer_arcs, paint_header_pill, paint_tracked_col_header,
    persona_card::paint_personas_column, resolve_active_lit_cached, tooltips_allowed,
    DeltaSurfaceCache, LayoutMetrics, StageDeltaView, State, COL_INSET_X, HEADER_GAP,
};
use crate::desktop::{
    delta::{
        service::{BlobFetchState, DeltaService, Priority},
        ui as delta_ui, ArchiveDeltaData, ChangeKind, CodeHunkLine, DeltaResult, DeltaVisual,
        FileRevision, FileRevisionLedger, RevisionSource,
    },
    design, theme,
};
use eframe::egui::{
    self, pos2, vec2, Align, Color32, CornerRadius, CursorIcon, Margin, Pos2, Rect, RichText,
    Sense, Shape, Stroke, StrokeKind, TextStyle, TextWrapMode, Ui, UiBuilder, WidgetText,
};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

const DELTA_HEADER_H: f32 = 26.0_f32;
const DELTA_FILE_BAR_H: f32 = 22.0_f32;
const DELTA_FILMSTRIP_H: f32 = 114.0_f32;
const DELTA_STEP_H: f32 = 88.0_f32;
const DELTA_SCRUBBER_H: f32 = 14.0_f32;
const DELTA_STEP_GAP: f32 = 8.0_f32;
const DELTA_PLAY_INTERVAL_SECS: f64 = 1.5_f64;

/// Paper Light structural UI stroke (`>= 3.0:1` non-text contrast on `p.plinth` / `p.field`).
#[inline]
fn light_ui_stroke(p: theme::Palette) -> Color32 {
    p.border.lerp_to_gamma(p.muted, 0.65_f32)
}

pub(super) fn delta_is_visual(delta: Option<&DeltaResult>) -> bool {
    crate::desktop::delta::ui::is_visual_delta(delta)
}

pub(super) fn revision_format_badge(
    rev: &FileRevision,
    delta: Option<&DeltaResult>,
) -> (&'static str, Color32) {
    if let Some(pv) = delta.and_then(|res| res.visual.preview()) {
        return (pv.probe.presentation.tag, pv.probe.presentation.color);
    }
    let media = (!rev.current.media.trim().is_empty()).then_some(rev.current.media.as_str());
    let pres = crate::desktop::renderers::probe_path(&rev.current.path, media);
    (pres.tag, pres.color)
}

pub(super) fn compact_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * 1024;
    const GB: u64 = 1024 * 1024 * 1024;
    if bytes >= GB {
        let v = bytes as f64 / GB as f64;
        if v >= 10.0 {
            format!("{v:.0} GB")
        } else {
            format!("{v:.1} GB")
        }
    } else if bytes >= MB {
        let v = bytes as f64 / MB as f64;
        if v >= 10.0 {
            format!("{v:.0} MB")
        } else {
            format!("{v:.1} MB")
        }
    } else if bytes >= KB {
        let v = bytes as f64 / KB as f64;
        if v >= 10.0 {
            format!("{v:.0} KB")
        } else {
            format!("{v:.1} KB")
        }
    } else {
        format!("{bytes} B")
    }
}

fn compact_stat_num(v: f64) -> String {
    let a = v.abs();
    if !v.is_finite() {
        return "—".to_owned();
    }
    if a >= 1_000_000.0 {
        format!("{:.1}M", v / 1_000_000.0)
    } else if a >= 10_000.0 {
        format!("{:.0}k", v / 1_000.0)
    } else if a >= 1_000.0 {
        format!("{:.1}k", v / 1_000.0)
    } else if (v - v.round()).abs() < 1e-6 {
        format!("{v:.0}")
    } else if a >= 10.0 {
        format!("{v:.1}")
    } else {
        format!("{v:.2}")
    }
}

fn archive_compact_stat(a: &ArchiveDeltaData, p: theme::Palette) -> Option<(String, Color32)> {
    let add = a.added.len();
    let modif = a.modified.len();
    let rem = a.removed.len();
    if add > 0 && modif == 0 && rem == 0 {
        let noun = if add == 1 { "file" } else { "files" };
        Some((format!("+{add} {noun}"), p.green))
    } else if rem > 0 && add == 0 && modif == 0 {
        let noun = if rem == 1 { "file" } else { "files" };
        Some((format!("−{rem} {noun}"), p.coral))
    } else if modif > 0 && add == 0 && rem == 0 {
        let noun = if modif == 1 { "file" } else { "files" };
        Some((format!("~{modif} {noun}"), p.amber))
    } else if add + modif + rem > 0 {
        let mut parts = Vec::with_capacity(3);
        if add > 0 {
            parts.push(format!("+{add}"));
        }
        if modif > 0 {
            parts.push(format!("~{modif}"));
        }
        if rem > 0 {
            parts.push(format!("−{rem}"));
        }
        Some((parts.join(" "), p.amber))
    } else {
        None
    }
}

fn is_byte_identical_revision(rev: &FileRevision) -> bool {
    rev.previous.as_ref().is_some_and(|prev| {
        !prev.blob_digest.is_empty() && prev.blob_digest == rev.current.blob_digest
    })
}

fn is_metadata_or_identical_revision(rev: &FileRevision, delta: Option<&DeltaResult>) -> bool {
    rev.change_kind == ChangeKind::MetadataOnly
        || is_byte_identical_revision(rev)
        || delta.is_some_and(|d| {
            matches!(d.visual, DeltaVisual::SummaryOnly { .. })
                || d.headline.trim().eq_ignore_ascii_case("Unchanged")
        })
}

fn short_digest(digest: &str) -> String {
    let hex = digest.trim().strip_prefix("sha256:").unwrap_or(digest.trim());
    let prefix: String = hex.chars().take(6).collect();
    if prefix.is_empty() {
        "none".to_owned()
    } else if hex.chars().count() > 6 {
        format!("#{prefix}…")
    } else {
        format!("#{prefix}")
    }
}

fn revision_line_counts(delta: Option<&DeltaResult>) -> Option<(usize, usize)> {
    let d = delta?;
    match &d.visual {
        DeltaVisual::Code(c) if c.added_lines > 0 || c.removed_lines > 0 => {
            Some((c.added_lines, c.removed_lines))
        }
        DeltaVisual::Document(doc) if doc.added_lines > 0 || doc.removed_lines > 0 => {
            Some((doc.added_lines, doc.removed_lines))
        }
        DeltaVisual::RichPreview(r) => r
            .secondary_hunks
            .as_ref()
            .filter(|h| h.added_lines > 0 || h.removed_lines > 0)
            .map(|h| (h.added_lines, h.removed_lines)),
        _ => None,
    }
}

fn line_delta_stat(added: usize, removed: usize, p: theme::Palette) -> Option<(String, Color32)> {
    match (added, removed) {
        (0, 0) => None,
        (a, 0) => Some((format!("+{a}"), p.green)),
        (0, r) => Some((format!("−{r}"), p.coral)),
        (a, r) => {
            let tone = if a > r {
                p.green
            } else if r > a {
                p.coral
            } else {
                p.amber
            };
            Some((format!("+{a} −{r}"), tone))
        }
    }
}

pub(super) fn revision_compact_stat(
    rev: &FileRevision,
    delta: Option<&DeltaResult>,
    p: theme::Palette,
) -> Option<(String, Color32)> {
    if rev.change_kind == ChangeKind::MetadataOnly || is_byte_identical_revision(rev) {
        return Some(("Meta · 0 B".to_owned(), p.amber));
    }
    if let Some(d) = delta {
        match &d.visual {
            DeltaVisual::Code(c) => {
                if let Some(s) = line_delta_stat(c.added_lines, c.removed_lines, p) {
                    return Some(s);
                }
            }
            DeltaVisual::Document(doc) => {
                if let Some(s) = line_delta_stat(doc.added_lines, doc.removed_lines, p) {
                    return Some(s);
                }
                if !doc.modified_sections.is_empty() {
                    return Some((format!("~{} sec", doc.modified_sections.len()), p.amber));
                }
            }
            DeltaVisual::Metrics(m) => {
                if let Some((b, a)) = m.row_delta {
                    let tone = if a >= b { p.teal } else { p.amber };
                    return Some((format!("{b}→{a}r"), tone));
                }
                if let Some(hero) = m
                    .rows
                    .iter()
                    .find(|r| r.numeric_before.is_some() && r.numeric_after.is_some())
                {
                    let b = hero.numeric_before.unwrap_or(0.0);
                    let a = hero.numeric_after.unwrap_or(0.0);
                    let tone = if a >= b { p.green } else { p.coral };
                    return Some((
                        format!("{}→{}", compact_stat_num(b), compact_stat_num(a)),
                        tone,
                    ));
                }
                if m.added_keys > 0 || m.modified_keys > 0 || m.removed_keys > 0 {
                    let mut parts = Vec::with_capacity(3);
                    if m.added_keys > 0 {
                        parts.push(format!("+{}", m.added_keys));
                    }
                    if m.modified_keys > 0 {
                        parts.push(format!("~{}", m.modified_keys));
                    }
                    if m.removed_keys > 0 {
                        parts.push(format!("−{}", m.removed_keys));
                    }
                    return Some((parts.join(" "), p.amber));
                }
            }
            DeltaVisual::Archive(a) => {
                if let Some(s) = archive_compact_stat(a, p) {
                    return Some(s);
                }
            }
            DeltaVisual::Image(img) => {
                if let Some(pct) = img.changed_pct.filter(|v| v.is_finite()) {
                    return Some((format!("{pct:.0}% Δ"), p.teal));
                }
                return Some((format!("{}×{}", img.after_size[0], img.after_size[1]), p.teal));
            }
            DeltaVisual::RichPreview(r) => {
                if let Some(h) = &r.secondary_hunks {
                    if let Some(s) = line_delta_stat(h.added_lines, h.removed_lines, p) {
                        return Some(s);
                    }
                }
                if let Some(a) = &r.secondary_archive {
                    if let Some(s) = archive_compact_stat(a, p) {
                        return Some(s);
                    }
                }
            }
            DeltaVisual::SummaryOnly { .. } => {
                return Some(("Meta · 0 B".to_owned(), p.amber));
            }
            DeltaVisual::Kicad(_) => {}
        }
        if let Some((txt, col)) = d.chips.first() {
            if txt.trim().eq_ignore_ascii_case("Unchanged") {
                return Some(("Meta · 0 B".to_owned(), p.amber));
            }
            return Some((txt.clone(), *col));
        }
    }
    if let Some(bd) = rev.byte_delta() {
        if bd > 0 {
            return Some((format!("+{}", compact_bytes(bd.unsigned_abs())), p.green));
        } else if bd < 0 {
            return Some((format!("−{}", compact_bytes(bd.unsigned_abs())), p.coral));
        } else if rev.previous.is_some() {
            return Some(("Meta · 0 B".to_owned(), p.amber));
        }
    }
    rev.current.bytes.map(|b| (compact_bytes(b), p.muted))
}

fn revision_format_tone(rev: &FileRevision, p: theme::Palette) -> Color32 {
    let ext = rev.ext();
    match ext.as_str() {
        "kicad_pcb" | "kicad_sch" | "kicad_mod" | "kicad_sym" | "kicad_pro" | "spice" | "cir"
        | "net" => p.teal,
        "json" | "jsonl" | "csv" | "tsv" | "yaml" | "yml" | "toml" | "xml" | "rpt" | "drc"
        | "erc" => p.amber,
        "py" | "rs" | "ts" | "tsx" | "js" | "jsx" | "c" | "h" | "cpp" | "hpp" | "cc" | "go"
        | "sh" | "bash" | "sql" | "html" | "css" => p.blue,
        "md" | "markdown" | "txt" | "ipynb" | "pdf" => p.purple,
        "svg" | "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" | "stl" | "obj" | "glb"
        | "gltf" => p.accent,
        _ => {
            let media = rev.current.media.to_ascii_lowercase();
            if media.contains("json") {
                p.amber
            } else if media.contains("svg") || media.starts_with("image/") {
                p.accent
            } else if media.contains("markdown") {
                p.purple
            } else if media.starts_with("text/") {
                p.blue
            } else {
                p.muted
            }
        }
    }
}

pub(super) fn revision_headline(rev: &FileRevision, delta: Option<&DeltaResult>) -> String {
    if let Some(d) = delta {
        let h = d.headline.trim();
        if !h.is_empty() {
            return h.to_owned();
        }
    }
    let desc = rev.description.trim();
    if !desc.is_empty() {
        return desc.to_owned();
    }
    match rev.change_kind {
        ChangeKind::Created => "Created file".to_owned(),
        ChangeKind::PathRecreated => "Recreated file".to_owned(),
        ChangeKind::Retired => "Retired file".to_owned(),
        ChangeKind::MetadataOnly => "Updated metadata".to_owned(),
        ChangeKind::Modified => "Updated file".to_owned(),
    }
}

fn revision_visual_rank(rev: &FileRevision) -> u8 {
    let ext = rev.ext();
    match ext.as_str() {
        "kicad_pcb" | "kicad_sch" => 0,
        "svg" | "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" => 1,
        "json" | "jsonl" | "csv" | "tsv" | "yaml" | "yml" | "toml" | "rpt" | "drc" | "erc" => 2,
        "rs" | "py" | "ts" | "tsx" | "js" | "jsx" | "c" | "h" | "cpp" | "go" | "md" | "markdown" => {
            3
        }
        _ => {
            let media = rev.current.media.to_ascii_lowercase();
            if media.contains("svg") || media.starts_with("image/") {
                1
            } else if media.contains("json") {
                2
            } else if media.starts_with("text/") {
                3
            } else {
                4
            }
        }
    }
}

type DeliveryRevRank = (bool, u8, bool, i64);
type BestDeliveryRev<'a> = Option<(DeliveryRevRank, &'a FileRevision)>;

fn consider_delivery_revision<'a>(
    best: &mut BestDeliveryRev<'a>,
    rev: &'a FileRevision,
    exact_match: bool,
) {
    let rank = revision_visual_rank(rev);
    let has_prev = rev.previous.is_some();
    let score = (exact_match, u8::MAX.saturating_sub(rank), has_prev, rev.sort_order);
    if best.as_ref().is_none_or(|(b_score, _)| score > *b_score) {
        *best = Some((score, rev));
    }
}

pub(super) fn match_delivery_revision<'a>(
    d: &DeliveryNode,
    ledger: &'a FileRevisionLedger,
) -> Option<&'a FileRevision> {
    let mut best: BestDeliveryRev<'_> = None;

    // 1. O(1) indexed direct delivery-ref matches
    if let Some(idxs) = ledger.by_delivery_ref.get(&d.reference) {
        for &idx in idxs {
            if let Some(rev) = ledger.revisions.get(idx) {
                consider_delivery_revision(&mut best, rev, true);
            }
        }
    }

    // 2. O(1) indexed exact asset-handle matches for delivery artifacts
    for art in &d.artifacts {
        if !art.reference.is_empty() {
            if let Some(&idx) = ledger.by_asset_handle.get(&art.reference) {
                if let Some(rev) = ledger.revisions.get(idx) {
                    consider_delivery_revision(&mut best, rev, true);
                }
            }
        }
    }

    // 3. Fallback O(1) latest-by-path match only when no exact match was found
    if best.is_none() {
        for art in &d.artifacts {
            if art.path.is_empty() {
                continue;
            }
            let idxs = ledger.by_path.get(&art.path).or_else(|| {
                art.path
                    .strip_prefix("./")
                    .and_then(|stripped| ledger.by_path.get(stripped))
            });
            if let Some(latest) = idxs
                .and_then(|v| v.last().copied())
                .and_then(|idx| ledger.revisions.get(idx))
            {
                consider_delivery_revision(&mut best, latest, false);
            }
        }
    }

    best.map(|(_, rev)| rev)
}

// ---------------------------------------------------------------------------
// Enhancement B: In-Place Visual Delta Stage (ZERO Popup Windows!)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_expanded_delta_stage(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    stream: &StreamMonitorState,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    delta_view: &mut StageDeltaView,
    scoped_personas: &[&PersonaNow],
    stage_rect: Rect,
    ui_now: f64,
    time: f64,
    animating: bool,
    keyboard_free: bool,
    focus: &mut Focus,
    actions: &mut Actions,
    p: theme::Palette,
    dark: bool,
) {
    let any_live = scoped_personas.iter().any(|person| person.state.is_live());

    // Drop stale persona filter if persona no longer exists and has no ledger entries (O(1))
    if delta_view.persona_filter.as_deref().is_some_and(|pid| {
        view.model.persona(pid).is_none() && ledger.persona_revision_count(pid) == 0
    }) {
        delta_view.persona_filter = None;
    }

    // Pre-resolve chronological revision set & selection BEFORE painting the left rail so the
    // active delta's author card (e.g. Kestrel on #4) highlights on the very same frame.
    let (_pre_files, pre_indices) =
        ensure_delta_surface_cache(state, view, ledger, delta_view, p, dark);
    let mut pre_selected_idx = resolve_selected_chrono_idx(ledger, delta_view, &pre_indices);
    apply_delta_navigation(
        ui,
        ledger,
        delta_view,
        &pre_indices,
        &mut pre_selected_idx,
        ui_now,
        keyboard_free,
    );

    let show_left_rail = stage_rect.width() >= 760.0_f32;
    let delta_rect = if show_left_rail {
        let gutter_w = 28.0_f32;
        let rail_w = 256.0_f32;
        let divider_w = 14.0_f32;
        let col1_x0 = stage_rect.left() + gutter_w;
        let col1_x1 = col1_x0 + rail_w;
        let divider_x = col1_x1 + divider_w * 0.5_f32;
        let delta_x0 = col1_x1 + divider_w;

        let rail_header = Rect::from_min_max(
            pos2(stage_rect.left(), stage_rect.top()),
            pos2(col1_x1, stage_rect.top() + DELTA_HEADER_H),
        );
        let body_top = rail_header.bottom() + HEADER_GAP;
        let body_bottom = stage_rect.bottom().max(body_top + 64.0_f32);
        let col1_rect = Rect::from_min_max(pos2(col1_x0, body_top), pos2(col1_x1, body_bottom));
        let body_clip =
            Rect::from_min_max(pos2(stage_rect.left(), body_top), pos2(col1_x1, body_bottom));

        // Left Rail editorial header (`PERSONAS` + optional `All personas` reset pill)
        let allow_tooltips = tooltips_allowed(ui, view);
        let cy = rail_header.center().y;
        let rail_left = col1_x0 + COL_INSET_X;
        let rail_right = col1_x1 - COL_INSET_X;
        let mut right_edge = rail_right;
        if delta_view.persona_filter.is_some() {
            if let Some(res) = paint_header_pill(
                ui,
                right_edge,
                cy,
                "All personas",
                p.teal,
                "Show visual deltas across all personas",
                "delta-rail-all-personas",
                allow_tooltips,
                p,
                dark,
            ) {
                if res.clicked {
                    delta_view.persona_filter = None;
                    delta_view.file_filter = None;
                    delta_view.playing = false;
                }
                right_edge = res.rect.left() - 6.0_f32;
            }
        }
        let rail_painter = ui.painter().with_clip_rect(rail_header.intersect(ui.clip_rect()));
        let rail_full = if scoped_personas.is_empty() {
            "PERSONAS".to_owned()
        } else {
            format!("PERSONAS · {}", scoped_personas.len())
        };
        paint_tracked_col_header(
            ui,
            &rail_painter,
            rail_left,
            right_edge,
            cy,
            &[rail_full.as_str(), "PERSONAS"],
            p,
        );

        let has_focus = *focus != Focus::None;
        let active_lit = resolve_active_lit_cached(state, view, focus);
        let mut next_hovered: Option<Node> = None;
        let mut persona_order: Vec<(&str, Rect)> = Vec::with_capacity(scoped_personas.len());
        let mut persona_rects: BTreeMap<&str, Rect> = BTreeMap::new();

        ui.scope_builder(
            UiBuilder::new()
                .id_salt("stage-delta-left-rail")
                .max_rect(col1_rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
            |ui| {
                paint_personas_column(
                    ui,
                    view,
                    stream,
                    ledger,
                    delta_service,
                    delta_view,
                    scoped_personas,
                    col1_rect,
                    &active_lit,
                    has_focus,
                    state.hovered.as_ref(),
                    time,
                    animating,
                    true,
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

        let rail_layout = LayoutMetrics {
            header: rail_header,
            body_clip,
            gutter_x0: stage_rect.left(),
            col1: col1_rect,
            col2: Rect::NOTHING,
            col3: Rect::NOTHING,
        };
        let conn_painter = ui.painter().with_clip_rect(body_clip.intersect(ui.clip_rect()));
        paint_peer_arcs(
            ui,
            &conn_painter,
            view,
            &rail_layout,
            scoped_personas,
            &persona_order,
            &active_lit,
            time,
            animating,
            focus,
            actions,
            p,
            dark,
        );

        if next_hovered != state.hovered {
            state.hovered = next_hovered;
            ui.ctx().request_repaint();
        }

        // Whisper-quiet vertical hairline separating Col 1 Rail and Expanded Visual Delta Stage
        ui.painter().vline(
            divider_x,
            (stage_rect.top() + 8.0_f32)..=(stage_rect.bottom() - 8.0_f32).max(stage_rect.top() + 8.0_f32),
            Stroke::new(
                0.75_f32,
                p.hairline.gamma_multiply(if dark { 0.55_f32 } else { 0.65_f32 }),
            ),
        );

        Rect::from_min_max(
            pos2(delta_x0, stage_rect.top()),
            pos2(stage_rect.right().max(delta_x0 + 240.0_f32), stage_rect.bottom()),
        )
    } else {
        stage_rect
    };

    // Right Expanded Delta Surface (occupies Col 2 + Col 3, or full width on < 760px)
    ui.scope_builder(
        UiBuilder::new()
            .id_salt("stage-visual-delta-surface")
            .max_rect(delta_rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
        |ui| {
            paint_delta_surface(
                ui,
                view,
                state,
                ledger,
                delta_service,
                delta_view,
                delta_rect,
                show_left_rail,
                any_live,
                ui_now,
                time,
                animating,
                p,
                dark,
            );
        },
    );
}

fn resolve_selected_chrono_idx(
    ledger: &FileRevisionLedger,
    delta_view: &StageDeltaView,
    filtered_indices: &[usize],
) -> usize {
    let total = filtered_indices.len();
    if total == 0 {
        return 0;
    }
    let latest = total.saturating_sub(1);
    if delta_view.follow_live && !delta_view.playing {
        return latest;
    }
    delta_view
        .selected_rev_id
        .and_then(|id| {
            let &rev_idx = ledger.by_id.get(&id)?;
            filtered_indices
                .binary_search(&rev_idx)
                .ok()
                .or_else(|| filtered_indices.iter().position(|&i| i == rev_idx))
        })
        .unwrap_or(latest)
}

fn apply_delta_navigation(
    ui: &mut Ui,
    ledger: &FileRevisionLedger,
    delta_view: &mut StageDeltaView,
    filtered_indices: &[usize],
    selected_idx: &mut usize,
    ui_now: f64,
    keyboard_free: bool,
) {
    let total = filtered_indices.len();
    if total == 0 {
        delta_view.playing = false;
        return;
    }
    let latest = total.saturating_sub(1);
    *selected_idx = (*selected_idx).min(latest);

    // Chronological keyboard stepping: `←` older (`selected_idx - 1`), `→` newer (`selected_idx + 1`)
    if keyboard_free && total > 1 {
        if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft))
            && *selected_idx > 0
        {
            *selected_idx = selected_idx.saturating_sub(1);
            if let Some(rev) = ledger.revisions.get(filtered_indices[*selected_idx]) {
                delta_view.selected_rev_id = Some(rev.id);
            }
            delta_view.follow_live = false;
            delta_view.playing = false;
        } else if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight))
            && *selected_idx < latest
        {
            *selected_idx = selected_idx.saturating_add(1);
            if let Some(rev) = ledger.revisions.get(filtered_indices[*selected_idx]) {
                delta_view.selected_rev_id = Some(rev.id);
            }
            delta_view.follow_live = false;
            delta_view.playing = false;
        }
    }

    // Auto-play stepping chronologically oldest (#1) → newest (#N) every 1.5s (stops cleanly at latest)
    if total <= 1 {
        delta_view.playing = false;
    } else if delta_view.playing {
        if !ui_now.is_finite() {
            delta_view.playing = false;
        } else {
            if !delta_view.last_step_at.is_finite()
                || delta_view.last_step_at <= 0.0_f64
                || ui_now < delta_view.last_step_at
            {
                delta_view.last_step_at = ui_now;
            }
            let elapsed = (ui_now - delta_view.last_step_at).max(0.0_f64);
            if elapsed >= DELTA_PLAY_INTERVAL_SECS {
                if *selected_idx < latest {
                    *selected_idx = selected_idx.saturating_add(1);
                    if let Some(rev) = ledger.revisions.get(filtered_indices[*selected_idx]) {
                        delta_view.selected_rev_id = Some(rev.id);
                    }
                    delta_view.last_step_at = ui_now;
                } else {
                    delta_view.playing = false;
                }
            }
            if delta_view.playing {
                let raw_rem = DELTA_PLAY_INTERVAL_SECS - (ui_now - delta_view.last_step_at);
                let rem = if raw_rem.is_finite() {
                    raw_rem
                        .clamp(0.05_f64, DELTA_PLAY_INTERVAL_SECS)
                        .max(0.0_f64)
                } else {
                    DELTA_PLAY_INTERVAL_SECS
                };
                ui.ctx().request_repaint_after(Duration::from_secs_f64(rem));
            }
        }
    }

    if let Some(rev) = ledger.revisions.get(filtered_indices[*selected_idx]) {
        delta_view.selected_rev_id = Some(rev.id);
    }
}

#[allow(clippy::too_many_arguments)]
fn ensure_delta_surface_cache(
    state: &mut State,
    view: &View,
    ledger: &FileRevisionLedger,
    delta_view: &mut StageDeltaView,
    p: theme::Palette,
    dark: bool,
) -> (Arc<Vec<DeltaFileChipInfo>>, Arc<Vec<usize>>) {
    if let Some(cache) = &state.delta_surface_cache {
        if cache.ledger_generation == ledger.generation
            && cache.records_generation == view.model.records_generation
            && cache.dark == dark
            && cache.scope_work.as_deref() == view.scope_work
            && cache.persona_filter.as_deref() == delta_view.persona_filter.as_deref()
            && cache.file_filter.as_deref() == delta_view.file_filter.as_deref()
        {
            return (
                Arc::clone(&cache.top_files),
                Arc::clone(&cache.filtered_rev_indices),
            );
        }
    }

    // 1. Collect chronological oldest→newest revision indices (`#1 -> #2 -> ... -> #N`)
    //    filtered by work scope and persona_filter.
    let persona_indices: Vec<usize> = match (view.scope_work, delta_view.persona_filter.as_deref()) {
        (None, None) => (0..ledger.revisions.len()).collect(),
        (None, Some(pid)) => ledger
            .by_persona
            .get(pid)
            .cloned()
            .unwrap_or_default(),
        (Some(wid), Some(pid)) => ledger
            .by_persona
            .get(pid)
            .map(|idxs| {
                idxs.iter()
                    .copied()
                    .filter(|&idx| ledger.revisions.get(idx).is_some_and(|rev| rev.work_id == wid))
                    .collect()
            })
            .unwrap_or_default(),
        (Some(wid), None) => ledger.work_revision_indices(wid).to_vec(),
    };

    // 2. Enumerate ALL distinct touched files before applying file_filter (zero silent omissions!)
    let top_files = Arc::new(collect_all_delta_files_indices(
        ledger,
        &persona_indices,
        delta_view.file_filter.as_deref(),
        p,
    ));

    // 3. Apply optional file_filter (auto-clearing if stale)
    let filtered_indices = match delta_view.file_filter.as_deref() {
        Some(fpath) => {
            let matched: Vec<usize> = persona_indices
                .iter()
                .copied()
                .filter(|&idx| {
                    ledger
                        .revisions
                        .get(idx)
                        .is_some_and(|r| r.current.path == fpath)
                })
                .collect();
            if matched.is_empty() && !persona_indices.is_empty() {
                delta_view.file_filter = None;
                Arc::new(persona_indices)
            } else {
                Arc::new(matched)
            }
        }
        None => Arc::new(persona_indices),
    };

    state.delta_surface_cache = Some(DeltaSurfaceCache {
        ledger_generation: ledger.generation,
        records_generation: view.model.records_generation,
        dark,
        scope_work: view.scope_work.map(str::to_owned),
        persona_filter: delta_view.persona_filter.clone(),
        file_filter: delta_view.file_filter.clone(),
        top_files: Arc::clone(&top_files),
        filtered_rev_indices: Arc::clone(&filtered_indices),
    });

    (top_files, filtered_indices)
}

#[allow(clippy::too_many_arguments)]
fn paint_delta_surface(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    delta_view: &mut StageDeltaView,
    delta_rect: Rect,
    show_left_rail: bool,
    any_live: bool,
    ui_now: f64,
    time: f64,
    animating: bool,
    p: theme::Palette,
    dark: bool,
) {
    let surface_w = delta_rect.width().max(240.0_f32);
    ui.set_width(surface_w);
    ui.spacing_mut().item_spacing.y = 6.0_f32;

    let (top_files, filtered_indices) =
        ensure_delta_surface_cache(state, view, ledger, delta_view, p, dark);
    let total = filtered_indices.len();
    let mut selected_idx = resolve_selected_chrono_idx(ledger, delta_view, &filtered_indices);
    if total > 0 {
        if let Some(rev) = ledger.revisions.get(filtered_indices[selected_idx]) {
            delta_view.selected_rev_id = Some(rev.id);
        }
    }

    // Zone 1: Micro-header (`DELTA_HEADER_H`, height-bounded `egui::Sides`)
    paint_delta_micro_header(
        ui,
        view,
        ledger,
        delta_view,
        &filtered_indices,
        &mut selected_idx,
        surface_w,
        show_left_rail,
        any_live,
        ui_now,
        time,
        animating,
        p,
        dark,
    );

    // Match the left `PERSONAS` rail body top edge (`DELTA_HEADER_H + HEADER_GAP`).
    let header_extra_gap = (HEADER_GAP - ui.spacing().item_spacing.y).max(0.0_f32);
    if header_extra_gap > 0.0_f32 {
        ui.add_space(header_extra_gap);
    }

    // Zone 1B: Complete File Filter Bar (enumerates ALL touched files without silent omission)
    if top_files.len() > 1 {
        paint_delta_file_filter_bar(
            ui,
            view,
            delta_view,
            &top_files,
            surface_w,
            p,
            dark,
        );
    }

    if total == 0 {
        let empty_h = (delta_rect.bottom() - ui.cursor().min.y).max(180.0_f32);
        paint_delta_empty_surface(ui, delta_view, surface_w, empty_h, p, dark);
        return;
    }

    // Zone 2: Chronological Visual Filmstrip (`#1 -> #2 -> ... -> #N`) + Author-Hue Scrubber
    paint_delta_filmstrip(
        ui,
        view,
        state,
        ledger,
        delta_service,
        delta_view,
        &filtered_indices,
        &mut selected_idx,
        surface_w,
        p,
        dark,
    );

    // Prefetch adjacent revisions so ←/→ and playback stepping feel instantaneous
    if selected_idx > 0 {
        if let Some(prev_rev) = filtered_indices
            .get(selected_idx.saturating_sub(1))
            .and_then(|&idx| ledger.revisions.get(idx))
        {
            delta_service.request_for_rev(prev_rev, Priority::Prefetch);
        }
    }
    if selected_idx.saturating_add(1) < total {
        if let Some(next_rev) = filtered_indices
            .get(selected_idx.saturating_add(1))
            .and_then(|&idx| ledger.revisions.get(idx))
        {
            delta_service.request_for_rev(next_rev, Priority::Prefetch);
        }
    }

    // Zone 3: Full Interactive Visual Diff Canvas / Rich "Open at the Seams" Metadata Inspector
    let Some(selected_rev) = ledger
        .revisions
        .get(filtered_indices[selected_idx.min(total.saturating_sub(1))])
    else {
        return;
    };
    let delta = delta_service.get_or_request_for_rev(selected_rev, Priority::Interactive);

    let remaining_h = (delta_rect.bottom() - ui.cursor().min.y).max(180.0_f32);
    let inner_margin = Margin::symmetric(10, 8);
    let inner_w =
        (surface_w - f32::from(inner_margin.left + inner_margin.right) - 2.0_f32).max(180.0_f32);
    let inner_h =
        (remaining_h - f32::from(inner_margin.top + inner_margin.bottom) - 2.0_f32).max(150.0_f32);
    let author_hue = if selected_rev.persona_id.is_empty() {
        p.teal
    } else {
        view.color(&selected_rev.persona_id)
    };

    let folio_resp = egui::Frame::new()
        .fill(p.panel)
        .stroke(Stroke::new(
            1.0_f32,
            if dark { p.border } else { light_ui_stroke(p) },
        ))
        .corner_radius(CornerRadius::same(10))
        .shadow(widgets::folio_shadow(dark))
        .inner_margin(inner_margin)
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.set_min_height(inner_h);
            ui.spacing_mut().item_spacing.y = 5.0_f32;
            let prov_h = 20.0_f32;
            paint_delta_revision_source_strip(
                ui,
                view,
                selected_rev,
                delta.as_deref(),
                inner_w,
                prov_h,
                p,
                dark,
            );
            let inspector_h = (inner_h - prov_h - 5.0_f32).max(120.0_f32);
            if is_metadata_or_identical_revision(selected_rev, delta.as_deref()) {
                paint_open_at_seams_metadata_inspector(
                    ui,
                    view,
                    ledger,
                    selected_rev,
                    delta.as_deref(),
                    delta_service,
                    delta_view,
                    inspector_h,
                    inner_w,
                    p,
                    dark,
                );
            } else {
                delta_ui::paint_delta_inspector(
                    ui,
                    selected_rev,
                    delta.as_deref(),
                    delta_service,
                    &mut delta_view.inspector,
                    inspector_h,
                    crate::desktop::delta::ui::DeltaChromeMode::Full,
                    p,
                    dark,
                );
            }
        });
    design::specimen_card_chrome(
        ui.painter(),
        folio_resp.response.rect,
        10.0_f32,
        Some(author_hue),
        p,
        dark,
    );
}

fn revision_source_badge(source: &RevisionSource, p: theme::Palette) -> (&'static str, Color32) {
    match source {
        RevisionSource::Workspace { .. } => ("WORKSPACE", p.teal),
        RevisionSource::Asset { .. } => ("ASSET", p.purple),
    }
}

fn format_revision_source_tooltip(source: &RevisionSource) -> String {
    match source {
        RevisionSource::Workspace {
            tool,
            path_rev,
            replacements,
        } => {
            let mut tip = String::from("Shared workspace file change");
            if !tool.is_empty() {
                tip.push_str(&format!("\nTool: {tool} · edit #{path_rev}"));
            } else {
                tip.push_str(&format!("\nWorkspace edit #{path_rev}"));
            }
            if let Some(n) = replacements.filter(|&n| n > 0) {
                let noun = if n == 1 { "replacement" } else { "replacements" };
                tip.push_str(&format!(" · {n} {noun}"));
            }
            tip
        }
        RevisionSource::Asset {
            asset_id,
            revision,
            tool,
        } => {
            let mut tip = format!("Published library asset\nAsset: {asset_id}@{revision}");
            if !tool.is_empty() {
                tip.push_str(&format!(" · {tool}"));
            }
            tip
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_delta_revision_source_strip(
    ui: &mut Ui,
    view: &View,
    rev: &FileRevision,
    delta: Option<&DeltaResult>,
    width: f32,
    height: f32,
    p: theme::Palette,
    dark: bool,
) {
    let who = if rev.persona_id.is_empty() {
        "Workspace"
    } else {
        view.model.label(&rev.persona_id)
    };
    let person_col = if rev.persona_id.is_empty() {
        p.teal
    } else {
        view.color(&rev.persona_id)
    };
    let person_ink = p.ink_on(person_col, p.panel);
    let (source_label, source_tone) = revision_source_badge(&rev.source, p);
    let tool_name = match &rev.source {
        RevisionSource::Workspace { tool, .. } | RevisionSource::Asset { tool, .. } => {
            tool.as_str()
        }
    };
    let time_txt = clock(rev.created);
    let who_cap = if width < 360.0_f32 { 14 } else { 24 };

    ui.allocate_ui_with_layout(
        vec2(width, height),
        egui::Layout::top_down(Align::Min),
        |ui| {
            ui.set_width(width);
            egui::Sides::new()
                .height(height)
                .spacing(8.0_f32)
                .shrink_left()
                .show(
                    ui,
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        let (dot_r, _) =
                            ui.allocate_exact_size(vec2(7.0_f32, height), Sense::hover());
                        ui.painter()
                            .circle_filled(dot_r.center(), 2.8_f32, person_ink);
                        ui.add(
                            egui::Label::new(
                                design::semibold(clip(who, who_cap), 11.5_f32).color(person_ink),
                            )
                            .truncate()
                            .selectable(false),
                        );
                        // Quiet borderless source tag (`WORKSPACE` / `ASSET`)
                        let src_fill = widgets::dual_wash(p, dark, source_tone);
                        let src_ink = p.ink_on(source_tone, src_fill);
                        let src_g = WidgetText::from(
                            design::mono_bold(source_label, 9.5_f32)
                                .extra_letter_spacing(0.4_f32)
                                .color(src_ink),
                        )
                        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
                        let ssz = src_g.size();
                        let max_src_h = if height.is_finite() {
                            height.max(15.0_f32)
                        } else {
                            15.0_f32
                        };
                        let raw_src_h = ssz.y.ceil() + 3.0_f32;
                        let src_h = if raw_src_h.is_finite() {
                            raw_src_h.clamp(15.0_f32, max_src_h)
                        } else {
                            15.0_f32
                        };
                        let src_w = if ssz.x.is_finite() {
                            ssz.x.ceil().max(0.0_f32) + 10.0_f32
                        } else {
                            10.0_f32
                        };
                        let (src_rect, src_resp) =
                            ui.allocate_exact_size(vec2(src_w, src_h), Sense::hover());
                        ui.painter().rect_filled(src_rect, CornerRadius::same(4), src_fill);
                        ui.painter().galley(
                            pos2(
                                src_rect.center().x - ssz.x * 0.5_f32,
                                src_rect.center().y - ssz.y * 0.5_f32,
                            ),
                            src_g,
                            src_ink,
                        );
                        if src_resp.hovered() && tooltips_allowed(ui, view) {
                            src_resp.on_hover_text(format_revision_source_tooltip(&rev.source));
                        }

                        // Unified honest diff metric pill (`+1` emerald + `−3` coral, or `Meta · 0 B`)
                        if width >= 340.0_f32 {
                            paint_unified_metric_pill(ui, rev, delta, height, p, dark);
                        }
                    },
                    |ui| {
                        // Right-to-left: rightmost widget first
                        ui.spacing_mut().item_spacing.x = 5.0_f32;
                        ui.add(
                            egui::Label::new(
                                RichText::new(&time_txt)
                                    .monospace()
                                    .size(10.0_f32)
                                    .color(p.muted),
                            )
                            .extend()
                            .selectable(false),
                        );
                        if !tool_name.is_empty() && width >= 420.0_f32 {
                            ui.add(
                                egui::Label::new(
                                    RichText::new("·")
                                        .monospace()
                                        .size(10.0_f32)
                                        .color(p.muted),
                                )
                                .extend()
                                .selectable(false),
                            );
                            ui.add(
                                egui::Label::new(
                                    RichText::new(tool_name)
                                        .monospace()
                                        .size(10.0_f32)
                                        .color(p.muted),
                                )
                                .extend()
                                .selectable(false),
                            );
                        }
                    },
                );
        },
    );
}

/// Renders an honest unified diff metric badge: split emerald `+a` / crimson `−r` when lines
/// changed (never misleading green `+1` for net `-2`), or crisp `Meta · 0 B` for metadata-only.
fn paint_unified_metric_pill(
    ui: &mut Ui,
    rev: &FileRevision,
    delta: Option<&DeltaResult>,
    max_h: f32,
    p: theme::Palette,
    dark: bool,
) {
    if let Some((added, removed)) = revision_line_counts(delta) {
        let add_txt = (added > 0).then(|| format!("+{added}"));
        let rem_txt = (removed > 0).then(|| format!("−{removed}"));
        let tone = if added > removed {
            p.green
        } else if removed > added {
            p.coral
        } else {
            p.amber
        };
        let fill = widgets::dual_wash(p, dark, tone);
        let add_col = p.ink_on(p.green, fill);
        let rem_col = p.ink_on(p.coral, fill);

        let add_g = add_txt.as_deref().map(|s| {
            WidgetText::from(design::mono_bold(s, 9.6_f32).color(add_col))
                .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small)
        });
        let rem_g = rem_txt.as_deref().map(|s| {
            WidgetText::from(design::mono_bold(s, 9.6_f32).color(rem_col))
                .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small)
        });
        let gap = if add_g.is_some() && rem_g.is_some() { 5.0_f32 } else { 0.0_f32 };
        let content_w = add_g.as_ref().map_or(0.0_f32, |g| g.size().x)
            + rem_g.as_ref().map_or(0.0_f32, |g| g.size().x)
            + gap;
        let h = max_h.min(16.0_f32);
        let (rect, _) = ui.allocate_exact_size(vec2((content_w + 10.0_f32).ceil(), h), Sense::hover());
        ui.painter().rect_filled(rect, CornerRadius::same(4), fill);
        let mut x = rect.left() + 5.0_f32;
        if let Some(g) = add_g {
            let sz = g.size();
            ui.painter().galley(pos2(x, rect.center().y - sz.y * 0.5_f32), g, add_col);
            x += sz.x + gap;
        }
        if let Some(g) = rem_g {
            let sz = g.size();
            ui.painter().galley(pos2(x, rect.center().y - sz.y * 0.5_f32), g, rem_col);
        }
        return;
    }

    if let Some((txt, tone)) = revision_compact_stat(rev, delta, p) {
        let fill = if tone == p.muted {
            p.field
        } else {
            widgets::dual_wash(p, dark, tone)
        };
        let ink = if tone == p.muted {
            p.muted
        } else {
            p.ink_on(tone, fill)
        };
        let g = WidgetText::from(design::mono_bold(&txt, 9.5_f32).color(ink))
            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
        let sz = g.size();
        let h = max_h.min(16.0_f32);
        let (rect, _) = ui.allocate_exact_size(vec2((sz.x + 10.0_f32).ceil(), h), Sense::hover());
        ui.painter().rect_filled(rect, CornerRadius::same(4), fill);
        ui.painter().galley(
            pos2(rect.center().x - sz.x * 0.5_f32, rect.center().y - sz.y * 0.5_f32),
            g,
            ink,
        );
    }
}

/// P0-1 Rich "Open at the Seams" Delta Inspector for metadata-only / byte-identical revisions:
/// replaces the triple `"Unchanged"` nested box in 65% dead void with ONE crisp byte-identical
fn format_revision_transition_labels(
    source: &RevisionSource,
    prev_asset_rev: Option<i64>,
) -> (String, String) {
    match source {
        RevisionSource::Asset { revision, .. } => {
            if *revision > 1 {
                let prev_v = prev_asset_rev.unwrap_or_else(|| revision.saturating_sub(1).max(1));
                (format!("v{prev_v}"), format!("v{revision}"))
            } else {
                ("none".to_owned(), format!("v{revision}"))
            }
        }
        RevisionSource::Workspace { path_rev, .. } => {
            if *path_rev > 1 {
                (
                    format!("#{}", path_rev.saturating_sub(1)),
                    format!("#{path_rev}"),
                )
            } else {
                ("none".to_owned(), format!("#{path_rev}"))
            }
        }
    }
}

/// Paint the Open-at-Seams structured metadata inspector: format badge, single byte-identical
/// badge, a structured `Before (v1) → After (v2)` metadata/scope transition table, path history
/// quick-jumps, and the full artifact content preview seam below.
#[allow(clippy::too_many_arguments)]
fn paint_open_at_seams_metadata_inspector(
    ui: &mut Ui,
    view: &View,
    ledger: &FileRevisionLedger,
    rev: &FileRevision,
    delta: Option<&DeltaResult>,
    delta_service: &mut DeltaService,
    delta_view: &mut StageDeltaView,
    avail_h: f32,
    avail_w: f32,
    p: theme::Palette,
    dark: bool,
) {
    let top_y = ui.cursor().min.y;
    let bottom_y = top_y + avail_h.max(140.0_f32);
    let (fmt_tag, fmt_col) = revision_format_badge(rev, delta);
    let rev_badge = rev.rev_badge();
    let byte_identical = is_byte_identical_revision(rev);
    let digest_short = short_digest(&rev.current.blob_digest);

    // Find immediately preceding revision for this path so we can show authentic Before → After transitions
    let path_revs = ledger.path_revisions(&rev.current.path);
    let prev_rev: Option<&FileRevision> = path_revs
        .iter()
        .copied()
        .rfind(|r| r.id != rev.id && r.sort_order <= rev.sort_order);

    let prev_asset_rev = prev_rev.and_then(|pr| match &pr.source {
        RevisionSource::Asset { revision: r, .. } => Some(*r),
        _ => None,
    });
    let (before_ver_lbl, after_ver_lbl) =
        format_revision_transition_labels(&rev.source, prev_asset_rev);

    // 1. Single clean header row: [FMT] filename · v1→v2 · ONE crisp byte-identical badge | size
    ui.allocate_ui_with_layout(
        vec2(avail_w, 24.0_f32),
        egui::Layout::top_down(Align::Min),
        |ui| {
            ui.set_width(avail_w);
            egui::Sides::new()
                .height(24.0_f32)
                .spacing(8.0_f32)
                .shrink_left()
                .show(
                    ui,
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0_f32;
                        let fmt_fill = widgets::dual_wash(p, dark, fmt_col);
                        let fmt_ink = p.ink_on(fmt_col, fmt_fill);
                        let fg = WidgetText::from(design::mono_bold(fmt_tag, 9.2_f32).color(fmt_ink))
                            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
                        let (fr, _) = ui.allocate_exact_size(vec2(fg.size().x.ceil() + 9.0_f32, 16.0_f32), Sense::hover());
                        ui.painter().rect_filled(fr, CornerRadius::same(4), fmt_fill);
                        ui.painter().galley(pos2(fr.center().x - fg.size().x * 0.5_f32, fr.center().y - fg.size().y * 0.5_f32), fg, fmt_ink);

                        ui.add(
                            egui::Label::new(design::semibold(&rev.current.path, 12.2_f32).color(p.text))
                                .truncate()
                                .selectable(false),
                        );

                        let ver_fill = p.field;
                        let vg = WidgetText::from(design::mono_bold(&rev_badge, 9.6_f32).color(p.muted))
                            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
                        let (vr, _) = ui.allocate_exact_size(vec2(vg.size().x.ceil() + 8.0_f32, 16.0_f32), Sense::hover());
                        ui.painter().rect_filled(vr, CornerRadius::same(4), ver_fill);
                        ui.painter().galley(pos2(vr.center().x - vg.size().x * 0.5_f32, vr.center().y - vg.size().y * 0.5_f32), vg, p.muted);

                        // ONE crisp badge (eliminates triple "Unchanged" duplication!)
                        let badge_txt = if byte_identical && !rev.current.blob_digest.is_empty() {
                            format!("Content byte-identical · {digest_short}")
                        } else if !rev.current.blob_digest.is_empty() {
                            format!("Metadata revision · {digest_short}")
                        } else {
                            "Metadata revision · 0 B".to_owned()
                        };
                        let bf = widgets::dual_wash(p, dark, p.teal);
                        let bi = p.ink_on(p.teal, bf);
                        let bg = WidgetText::from(design::mono_bold(&badge_txt, 9.6_f32).color(bi))
                            .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
                        let (br, _) = ui.allocate_exact_size(vec2(bg.size().x.ceil() + 10.0_f32, 17.0_f32), Sense::hover());
                        ui.painter().rect_filled(br, CornerRadius::same(8), bf);
                        ui.painter().rect_stroke(br, CornerRadius::same(8), Stroke::new(0.75_f32, bi.gamma_multiply(0.38_f32)), StrokeKind::Inside);
                        ui.painter().galley(pos2(br.center().x - bg.size().x * 0.5_f32, br.center().y - bg.size().y * 0.5_f32), bg, bi);
                    },
                    |ui| {
                        if let Some(bytes) = rev.current.bytes {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(compact_bytes(bytes))
                                        .monospace()
                                        .size(10.0_f32)
                                        .color(p.muted),
                                )
                                .extend()
                                .selectable(false),
                            );
                        }
                    },
                );
        },
    );

    // 2. Compact `Before (v1) → After (v2)` Metadata & Scope Transition Table
    let prev_snap = rev.previous.as_ref();
    let prev_author = prev_rev
        .map(|r| {
            if r.persona_id.is_empty() {
                "Workspace".to_owned()
            } else {
                view.model.label(&r.persona_id).to_owned()
            }
        })
        .unwrap_or_else(|| "—".to_owned());
    let curr_author = if rev.persona_id.is_empty() {
        "Workspace".to_owned()
    } else {
        view.model.label(&rev.persona_id).to_owned()
    };
    let prev_ref = prev_snap
        .map(|s| s.reference.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("—");
    let curr_ref = if rev.current.reference.is_empty() {
        rev_badge.as_str()
    } else {
        rev.current.reference.as_str()
    };
    let prev_path = prev_snap
        .map(|s| s.path.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("—");
    let curr_path = rev.current.path.as_str();

    let prev_note = prev_rev
        .map(|r| r.description.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("—");
    let curr_note = {
        let d = rev.description.trim();
        if !d.is_empty() {
            d
        } else if let Some(DeltaVisual::SummaryOnly { detail }) = delta.map(|x| &x.visual) {
            let dt = detail.trim();
            if !dt.is_empty() && !dt.eq_ignore_ascii_case("Unchanged") {
                dt
            } else {
                "Metadata / handle updated with identical file bytes"
            }
        } else {
            "Metadata / handle updated with identical file bytes"
        }
    };

    let format_delivery_scopes = |refs: &[String]| -> String {
        if refs.is_empty() {
            return "—".to_owned();
        }
        let mut items = Vec::with_capacity(refs.len().min(2));
        for dref in refs.iter().take(2) {
            if let Some(d) = view.model.delivery(dref) {
                let sc = d.scope.trim();
                if !sc.is_empty() {
                    items.push(format!("{} ({})", clip(&d.title, 28), clip(sc, 24)));
                } else {
                    items.push(clip(&d.title, 40));
                }
            } else {
                items.push(clip(dref, 36));
            }
        }
        if refs.len() > 2 {
            items.push(format!("+{} more", refs.len() - 2));
        }
        items.join(" · ")
    };
    let prev_deliveries = prev_rev
        .map(|r| format_delivery_scopes(&r.delivery_refs))
        .unwrap_or_else(|| "—".to_owned());
    let curr_deliveries = format_delivery_scopes(&rev.delivery_refs);

    let prev_bytes_media = match prev_snap {
        Some(s) => {
            let sz = s.bytes.map(compact_bytes).unwrap_or_else(|| "—".to_owned());
            if s.media.trim().is_empty() {
                sz
            } else {
                format!("{sz} · {}", s.media.trim())
            }
        }
        None => "—".to_owned(),
    };
    let curr_bytes_media = {
        let sz = rev.current.bytes.map(compact_bytes).unwrap_or_else(|| "—".to_owned());
        if rev.current.media.trim().is_empty() {
            sz
        } else {
            format!("{sz} · {}", rev.current.media.trim())
        }
    };

    let mut rows: Vec<(&'static str, String, String, bool)> = Vec::with_capacity(6);
    rows.push((
        "Revision",
        prev_ref.to_owned(),
        curr_ref.to_owned(),
        prev_ref != curr_ref,
    ));
    rows.push((
        "Author",
        prev_author.clone(),
        curr_author.clone(),
        prev_author != curr_author,
    ));
    if prev_note != "—" || curr_note != "—" {
        rows.push((
            "Note / Scope",
            prev_note.to_owned(),
            curr_note.to_owned(),
            prev_note != curr_note,
        ));
    }
    if prev_deliveries != "—" || curr_deliveries != "—" {
        rows.push((
            "Deliveries",
            prev_deliveries.clone(),
            curr_deliveries.clone(),
            prev_deliveries != curr_deliveries,
        ));
    }
    if prev_path != curr_path && prev_path != "—" {
        rows.push((
            "Path",
            prev_path.to_owned(),
            curr_path.to_owned(),
            true,
        ));
    }
    rows.push((
        "Payload",
        prev_bytes_media.clone(),
        format!("{curr_bytes_media} · {digest_short}"),
        prev_bytes_media != curr_bytes_media || !byte_identical,
    ));

    let table_margin = Margin::symmetric(10, 7);
    let table_inner_w = (avail_w - f32::from(table_margin.left + table_margin.right) - 2.0_f32).max(160.0_f32);
    egui::Frame::new()
        .fill(p.plinth)
        .stroke(Stroke::new(
            0.85_f32,
            if dark { p.hairline } else { light_ui_stroke(p) },
        ))
        .corner_radius(CornerRadius::same(7))
        .inner_margin(table_margin)
        .show(ui, |ui| {
            ui.set_width(table_inner_w);
            ui.spacing_mut().item_spacing.y = 3.0_f32;
            let raw_field_w = table_inner_w * 0.18_f32;
            let field_w = if raw_field_w.is_finite() {
                raw_field_w.clamp(68.0_f32, 98.0_f32)
            } else {
                68.0_f32
            };
            let arrow_w = 18.0_f32;
            let col_w = ((table_inner_w - field_w - arrow_w - 18.0_f32) * 0.5_f32).max(48.0_f32);

            // Column headers: FIELD | BEFORE (v1) → AFTER (v2) (flush-left layout!)
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                ui.allocate_ui_with_layout(
                    vec2(field_w, 14.0_f32),
                    egui::Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.add(
                            egui::Label::new(design::mono_bold("METADATA", 9.0_f32).color(p.muted))
                                .truncate()
                                .selectable(false),
                        );
                    },
                );
                ui.allocate_ui_with_layout(
                    vec2(col_w, 14.0_f32),
                    egui::Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                design::mono_bold(format!("BEFORE ({before_ver_lbl})"), 9.0_f32)
                                    .color(p.muted),
                            )
                            .truncate()
                            .selectable(false),
                        );
                    },
                );
                ui.allocate_ui_with_layout(
                    vec2(arrow_w, 14.0_f32),
                    egui::Layout::centered_and_justified(egui::Direction::LeftToRight),
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new("→").monospace().size(9.5_f32).color(p.muted),
                            )
                            .selectable(false),
                        );
                    },
                );
                ui.allocate_ui_with_layout(
                    vec2(col_w, 14.0_f32),
                    egui::Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.add(
                            egui::Label::new(
                                design::mono_bold(format!("AFTER ({after_ver_lbl})"), 9.0_f32)
                                    .color(p.ink_on(p.amber, p.plinth)),
                            )
                            .truncate()
                            .selectable(false),
                        );
                    },
                );
            });

            let rule_y = ui.cursor().min.y;
            ui.painter().hline(
                ui.cursor().min.x..=(ui.cursor().min.x + table_inner_w),
                rule_y,
                Stroke::new(
                    0.7_f32,
                    if dark {
                        p.hairline
                    } else {
                        light_ui_stroke(p)
                    },
                ),
            );
            ui.add_space(2.0_f32);

            let after_hi = p.ink_on(p.amber, p.plinth);
            for (label, before_val, after_val, changed) in &rows {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                    ui.allocate_ui_with_layout(
                        vec2(field_w, 16.0_f32),
                        egui::Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.add(
                                egui::Label::new(
                                    design::medium(*label, 10.5_f32).color(p.muted),
                                )
                                .truncate()
                                .selectable(false),
                            );
                        },
                    );
                    ui.allocate_ui_with_layout(
                        vec2(col_w, 16.0_f32),
                        egui::Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(before_val).size(10.8_f32).color(p.muted),
                                )
                                .truncate()
                                .selectable(false),
                            );
                        },
                    );
                    ui.allocate_ui_with_layout(
                        vec2(arrow_w, 16.0_f32),
                        egui::Layout::centered_and_justified(egui::Direction::LeftToRight),
                        |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(if *changed { "→" } else { "=" })
                                        .monospace()
                                        .size(10.0_f32)
                                        .color(if *changed { after_hi } else { p.muted_subtle() }),
                                )
                                .selectable(false),
                            );
                        },
                    );
                    ui.allocate_ui_with_layout(
                        vec2(col_w, 16.0_f32),
                        egui::Layout::left_to_right(Align::Center),
                        |ui| {
                            let rt = if *changed {
                                design::semibold(after_val, 10.8_f32).color(p.text)
                            } else {
                                RichText::new(after_val).size(10.8_f32).color(p.muted)
                            };
                            ui.add(egui::Label::new(rt).truncate().selectable(false));
                        },
                    );
                });
            }

            // Optional path revision history quick-jump strip when file has multiple revisions
            if path_revs.len() > 1 {
                ui.add_space(2.0_f32);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(5.0_f32, 3.0_f32);
                    ui.label(
                        design::mono_bold("HISTORY", 9.0_f32).color(p.muted),
                    );
                    let allow_tips = tooltips_allowed(ui, view);
                    for pr in &path_revs {
                        let is_cur = pr.id == rev.id;
                        let badge = pr.rev_badge();
                        let tone = if is_cur {
                            p.teal
                        } else if is_byte_identical_revision(pr) {
                            p.muted
                        } else {
                            p.amber
                        };
                        if paint_delta_chip_btn(
                            ui,
                            &badge,
                            &format!(
                                "Jump to {} by {} ({})",
                                badge,
                                if pr.persona_id.is_empty() {
                                    "Workspace"
                                } else {
                                    view.model.label(&pr.persona_id)
                                },
                                clock(pr.created)
                            ),
                            tone,
                            is_cur,
                            !is_cur,
                            allow_tips,
                            p,
                            dark,
                        ) {
                            delta_view.selected_rev_id = Some(pr.id);
                            delta_view.follow_live = false;
                            delta_view.playing = false;
                        }
                    }
                });
            }
        });

    // 3. Artifact Content Preview Seam below (fills remaining space cleanly — zero 65% empty void!)
    let preview_h = (bottom_y - ui.cursor().min.y).max(110.0_f32);
    let preview_margin = Margin::symmetric(10, 8);
    let preview_inner_w =
        (avail_w - f32::from(preview_margin.left + preview_margin.right) - 2.0_f32).max(160.0_f32);
    let preview_inner_h =
        (preview_h - f32::from(preview_margin.top + preview_margin.bottom) - 2.0_f32).max(80.0_f32);

    egui::Frame::new()
        .fill(p.field)
        .stroke(Stroke::new(
            0.85_f32,
            if dark { p.hairline } else { light_ui_stroke(p) },
        ))
        .corner_radius(CornerRadius::same(7))
        .inner_margin(preview_margin)
        .show(ui, |ui| {
            ui.set_width(preview_inner_w);
            ui.set_min_height(preview_inner_h);
            ui.spacing_mut().item_spacing.y = 5.0_f32;

            let fetch_state = delta_service.get_or_request_blob_state(
                &rev.current.blob_digest,
                256 * 1024,
                ui.ctx(),
            );
            match fetch_state {
                BlobFetchState::Ready(bytes) => {
                    if let Ok(text) = std::str::from_utf8(&bytes) {
                        let line_count = text.lines().count();
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0_f32;
                            ui.label(
                                design::mono_bold("ARTIFACT PREVIEW SEAM", 9.4_f32)
                                    .extra_letter_spacing(0.6_f32)
                                    .color(p.ink_on(p.teal, p.field)),
                            );
                            ui.label(
                                RichText::new(format!(
                                    "{line_count} lines · {} · byte-identical snapshot",
                                    compact_bytes(bytes.len() as u64)
                                ))
                                .monospace()
                                .size(9.8_f32)
                                .color(p.muted),
                            );
                        });
                        let seam_y = ui.cursor().min.y;
                        ui.painter().hline(
                            ui.cursor().min.x..=(ui.cursor().min.x + preview_inner_w),
                            seam_y,
                            Stroke::new(
                                0.7_f32,
                                if dark { p.hairline } else { light_ui_stroke(p) },
                            ),
                        );

                        let scroll_h = (preview_inner_h - 24.0_f32).max(60.0_f32);
                        egui::ScrollArea::both()
                            .id_salt(("delta-seam-preview", rev.id))
                            .max_height(scroll_h)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 1.5_f32;
                                let max_lines = 400usize;
                                let num_w = if line_count >= 1000 { 38.0_f32 } else { 28.0_f32 };
                                for (idx, line) in text.lines().take(max_lines).enumerate() {
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 8.0_f32;
                                        ui.allocate_ui_with_layout(
                                            vec2(num_w, 15.0_f32),
                                            egui::Layout::right_to_left(Align::Center),
                                            |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        RichText::new(format!("{:>3}", idx + 1))
                                                            .monospace()
                                                            .size(10.0_f32)
                                                            .color(p.muted_subtle()),
                                                    )
                                                    .selectable(false),
                                                );
                                            },
                                        );
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(line)
                                                    .monospace()
                                                    .size(11.0_f32)
                                                    .color(p.text),
                                            )
                                            .extend(),
                                        );
                                    });
                                }
                                if line_count > max_lines {
                                    ui.add_space(4.0_f32);
                                    ui.label(
                                        design::italic(
                                            format!(
                                                "Showing first {max_lines} of {line_count} lines · full snapshot retained in ledger"
                                            ),
                                            10.5_f32,
                                        )
                                        .color(p.muted),
                                    );
                                }
                            });
                    } else {
                        ui.label(
                            design::mono_bold("BINARY ARTIFACT SEAM", 9.4_f32)
                                .color(p.ink_on(p.teal, p.field)),
                        );
                        ui.label(
                            RichText::new(format!(
                                "Binary payload ({}) · SHA-256 {}",
                                compact_bytes(bytes.len() as u64),
                                rev.current.blob_digest
                            ))
                            .monospace()
                            .size(10.5_f32)
                            .color(p.muted),
                        );
                        let hex_head: String = bytes
                            .iter()
                            .take(32)
                            .map(|b| format!("{b:02x}"))
                            .collect::<Vec<_>>()
                            .join(" ");
                        if !hex_head.is_empty() {
                            ui.label(
                                RichText::new(format!("Header bytes: {hex_head}"))
                                    .monospace()
                                    .size(10.2_f32)
                                    .color(p.text),
                            );
                        }
                    }
                }
                BlobFetchState::Loading => {
                    ui.label(
                        design::italic("Loading byte-identical artifact snapshot…", 11.2_f32)
                            .color(p.muted),
                    );
                }
                BlobFetchState::TooLarge => {
                    ui.label(
                        design::semibold("Large artifact snapshot (> 256 KB inline cap)", 11.5_f32)
                            .color(p.text),
                    );
                    ui.label(
                        RichText::new(format!(
                            "Content digest {} is byte-identical across {}",
                            rev.current.blob_digest, rev_badge
                        ))
                        .monospace()
                        .size(10.2_f32)
                        .color(p.muted),
                    );
                }
                BlobFetchState::Failed => {
                    ui.label(
                        RichText::new(format!(
                            "Snapshot digest {} · {}",
                            digest_short, curr_bytes_media
                        ))
                        .monospace()
                        .size(10.5_f32)
                        .color(p.muted),
                    );
                }
            }
        });
}

#[derive(Clone)]
pub(super) struct DeltaFileChipInfo {
    full_path: String,
    short_name: String,
    count: usize,
    tone: Color32,
}

fn delta_file_chip_rank(rev: &FileRevision) -> u8 {
    let name_lc = rev.short_name().to_ascii_lowercase();
    if name_lc.starts_with('.') || name_lc.starts_with('~') {
        return 8;
    }
    let ext = rev.ext();
    match ext.as_str() {
        "kicad_pcb" => 0,
        "kicad_sch" => 1,
        "drc" | "erc" | "rpt" => 2,
        "json" if name_lc.contains("drc") || name_lc.contains("erc") => 2,
        "svg" | "png" | "jpg" | "jpeg" | "webp" | "gif" | "bmp" => 3,
        "py" | "rs" | "ts" | "tsx" | "js" | "jsx" | "c" | "h" | "cpp" | "hpp" | "cc" | "go"
        | "sh" | "bash" => 4,
        "json" | "jsonl" | "csv" | "tsv" | "yaml" | "yml" | "toml" | "xml" => 5,
        "kicad_mod" | "kicad_sym" | "kicad_pro" | "spice" | "cir" | "net" => 6,
        "md" | "markdown" | "txt" | "ipynb" | "pdf" => 7,
        _ => {
            let media = rev.current.media.to_ascii_lowercase();
            if media.contains("svg") || media.starts_with("image/") {
                3
            } else if media.contains("json") {
                5
            } else if media.starts_with("text/") {
                7
            } else {
                8
            }
        }
    }
}

/// P0-3: Enumerate ALL distinct touched filenames in the delta set (NEVER silently cap at 3!).
fn collect_all_delta_files_indices(
    ledger: &FileRevisionLedger,
    rev_indices: &[usize],
    active_filter: Option<&str>,
    p: theme::Palette,
) -> Vec<DeltaFileChipInfo> {
    let mut stats: BTreeMap<&str, (usize, i64, &FileRevision)> = BTreeMap::new();
    for &idx in rev_indices {
        let Some(rev) = ledger.revisions.get(idx) else {
            continue;
        };
        stats
            .entry(rev.current.path.as_str())
            .and_modify(|(cnt, max_ord, latest)| {
                *cnt = cnt.saturating_add(1);
                if rev.sort_order >= *max_ord {
                    *max_ord = rev.sort_order;
                    *latest = rev;
                }
            })
            .or_insert((1, rev.sort_order, rev));
    }
    let mut ranked: Vec<(&str, usize, u8, i64, &FileRevision)> = stats
        .into_iter()
        .map(|(path, (cnt, ord, rev))| (path, cnt, delta_file_chip_rank(rev), ord, rev))
        .collect();
    ranked.sort_by(|a, b| {
        let a_active = active_filter.is_some_and(|af| af == a.0);
        let b_active = active_filter.is_some_and(|af| af == b.0);
        b_active
            .cmp(&a_active)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.3.cmp(&a.3))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| a.0.cmp(b.0))
    });

    ranked
        .into_iter()
        .map(|(path, count, _, _, rev)| DeltaFileChipInfo {
            full_path: path.to_owned(),
            short_name: rev.short_name().to_owned(),
            count,
            tone: revision_format_tone(rev, p),
        })
        .collect()
}

/// P0-3 Complete File Filter Bar: renders ALL distinct touched filenames cleanly without premature
/// ellipsis when width exists, and provides a clickable `+N files ▾` menu whenever files overflow.
#[allow(clippy::too_many_arguments)]
fn paint_delta_file_filter_bar(
    ui: &mut Ui,
    view: &View,
    delta_view: &mut StageDeltaView,
    all_files: &[DeltaFileChipInfo],
    surface_w: f32,
    p: theme::Palette,
    dark: bool,
) {
    let allow_tooltips = tooltips_allowed(ui, view);
    let cur_file_filter = delta_view.file_filter.clone();
    let total_revs: usize = all_files.iter().map(|f| f.count).sum();
    let mut next_file_filter: Option<Option<String>> = None;

    ui.allocate_ui_with_layout(
        vec2(surface_w, DELTA_FILE_BAR_H),
        egui::Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_width(surface_w);
            ui.spacing_mut().item_spacing.x = 5.0_f32;

            if surface_w >= 460.0_f32 {
                ui.add(
                    egui::Label::new(
                        design::mono_bold("FILES", 9.4_f32)
                            .extra_letter_spacing(0.7_f32)
                            .color(p.muted),
                    )
                    .extend()
                    .selectable(false),
                );
            }

            let all_sel = cur_file_filter.is_none();
            let all_lbl = format!("All ({total_revs})");
            if paint_delta_chip_btn(
                ui,
                &all_lbl,
                "Show changes across all touched files",
                p.teal,
                all_sel,
                true,
                allow_tooltips,
                p,
                dark,
            ) {
                next_file_filter = Some(None);
            }

            // Pre-shape every file chip with its full untruncated name (only cap single monster names > 210px)
            let mut overflow_files: Vec<&DeltaFileChipInfo> = Vec::new();
            let spacing = ui.spacing().item_spacing.x;

            for (idx, f) in all_files.iter().enumerate() {
                let is_sel = cur_file_filter.as_deref() == Some(f.full_path.as_str());
                let full_label = if f.count > 1 {
                    format!("{} · {}", f.short_name, f.count)
                } else {
                    f.short_name.clone()
                };
                let (galley, chip_w) = {
                    let (g, w) = shape_delta_chip(ui, &full_label);
                    if w <= 220.0_f32 {
                        (g, w)
                    } else {
                        let fitted = theme::elide_filename_to_width(
                            ui,
                            &f.short_name,
                            186.0_f32,
                            |s| design::mono_bold(s, 10.0_f32),
                        );
                        let lbl = if f.count > 1 {
                            format!("{fitted} · {}", f.count)
                        } else {
                            fitted.into_owned()
                        };
                        shape_delta_chip(ui, &lbl)
                    }
                };

                let remaining_after = all_files.len().saturating_sub(idx + 1);
                let overflow_reserve = if remaining_after > 0 {
                    // Reserve width for `+N files ▾` pill if following items won't all fit
                    let overflow_probe = format!("+{remaining_after} files ▾");
                    shape_delta_chip(ui, &overflow_probe).1 + spacing
                } else {
                    0.0_f32
                };

                let avail = ui.available_width();
                let fits_cleanly = if remaining_after == 0 {
                    chip_w <= avail + 0.5_f32
                } else {
                    chip_w + overflow_reserve <= avail + 0.5_f32
                };

                if !overflow_files.is_empty() || !fits_cleanly {
                    overflow_files.push(f);
                    continue;
                }

                if paint_delta_chip_btn_galley(
                    ui,
                    galley,
                    || {
                        format!(
                            "{} ({} revision{})",
                            f.full_path,
                            f.count,
                            if f.count == 1 { "" } else { "s" }
                        )
                    },
                    f.tone,
                    is_sel,
                    true,
                    allow_tooltips,
                    p,
                    dark,
                ) {
                    next_file_filter = if is_sel {
                        Some(None)
                    } else {
                        Some(Some(f.full_path.clone()))
                    };
                }
            }

            if !overflow_files.is_empty() {
                let n_more = overflow_files.len();
                let noun = if n_more == 1 { "file" } else { "files" };
                let btn_lbl = format!("+{n_more} {noun} ▾");
                let overflow_has_sel = overflow_files
                    .iter()
                    .any(|f| cur_file_filter.as_deref() == Some(f.full_path.as_str()));
                let tone = if overflow_has_sel { p.teal } else { p.muted };
                let fill = if overflow_has_sel {
                    p.panel.lerp_to_gamma(tone, if dark { 0.24_f32 } else { 0.14_f32 })
                } else {
                    p.field
                };
                let ink = if overflow_has_sel {
                    p.ink_on(tone, fill)
                } else {
                    p.text
                };
                let overflow_btn = ui
                    .add(
                        egui::Button::new(design::mono_bold(&btn_lbl, 9.8_f32).color(ink))
                            .small()
                            .fill(fill)
                            .stroke(Stroke::new(0.85_f32, p.border))
                            .corner_radius(CornerRadius::same(7))
                            .min_size(vec2(0.0_f32, 20.0_f32))
                            .wrap_mode(TextWrapMode::Extend),
                    )
                    .on_hover_cursor(CursorIcon::PointingHand);
                let overflow_btn = if allow_tooltips {
                    overflow_btn.on_hover_text("Browse all remaining touched files")
                } else {
                    overflow_btn
                };
                let popup_id = ui.id().with("delta-file-overflow-popup");
                egui::Popup::from_toggle_button_response(&overflow_btn)
                    .id(popup_id)
                    .gap(4.0_f32)
                    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
                    .width(248.0_f32)
                    .show(|ui| {
                        ui.spacing_mut().item_spacing.y = 2.0_f32;
                        for f in &overflow_files {
                            let is_sel = cur_file_filter.as_deref() == Some(f.full_path.as_str());
                            let prefix = if is_sel { "✓ " } else { "   " };
                            let row_txt = format!("{prefix}{} ({})", f.short_name, f.count);
                            let rich = if is_sel {
                                design::semibold(row_txt, 11.5_f32).color(p.ink(f.tone))
                            } else {
                                design::medium(row_txt, 11.5_f32).color(p.text)
                            };
                            let row_resp = ui
                                .add(
                                    egui::Button::new(rich)
                                        .frame(false)
                                        .min_size(vec2(ui.available_width(), 22.0_f32)),
                                )
                                .on_hover_cursor(CursorIcon::PointingHand);
                            let row_resp = if allow_tooltips {
                                row_resp.on_hover_text(&f.full_path)
                            } else {
                                row_resp
                            };
                            if row_resp.clicked() {
                                next_file_filter = if is_sel {
                                    Some(None)
                                } else {
                                    Some(Some(f.full_path.clone()))
                                };
                                ui.close();
                            }
                        }
                    });
            }
        },
    );

    if let Some(new_filter) = next_file_filter {
        delta_view.file_filter = new_filter;
        delta_view.playing = false;
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_delta_micro_header(
    ui: &mut Ui,
    view: &View,
    ledger: &FileRevisionLedger,
    delta_view: &mut StageDeltaView,
    filtered_indices: &[usize],
    selected_idx: &mut usize,
    surface_w: f32,
    show_left_rail: bool,
    any_live: bool,
    ui_now: f64,
    time: f64,
    animating: bool,
    p: theme::Palette,
    dark: bool,
) {
    let total = filtered_indices.len();
    let compact_controls = surface_w < 610.0_f32;
    let ultra_compact = surface_w < 490.0_f32;
    let allow_tooltips = tooltips_allowed(ui, view);

    let (scope_full, scope_short): (String, String) = match delta_view.persona_filter.as_deref() {
        Some(pid) => {
            let lbl = view.model.label(pid).to_owned();
            (lbl.clone(), lbl)
        }
        None => ("All personas".to_owned(), "All".to_owned()),
    };

    let has_persona_filter = delta_view.persona_filter.is_some();
    // Only show inline `×` clear-persona button when the left rail (which already owns `All personas`) is hidden.
    let show_inline_persona_clear = has_persona_filter && !show_left_rail;
    let mut clear_persona_filter = false;

    egui::Sides::new()
        .height(DELTA_HEADER_H)
        .spacing(8.0_f32)
        .shrink_left()
        .show(
            ui,
            |ui| {
                ui.spacing_mut().item_spacing.x = 6.0_f32;
                let left_avail = ui.available_width().max(64.0_f32);
                let clear_reserve = if show_inline_persona_clear { 26.0_f32 } else { 0.0_f32 };
                let title_budget = (left_avail - clear_reserve).max(64.0_f32);
                let shape_title = |ui: &Ui, text: &str| {
                    WidgetText::from(
                        design::mono_bold(text, 10.5_f32)
                            .extra_letter_spacing(0.85_f32)
                            .color(p.muted),
                    )
                    .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small)
                };
                let mut candidates: Vec<String> = Vec::with_capacity(3);
                candidates.push(format!("CHANGES · {scope_full} ({total})"));
                if scope_full != scope_short {
                    candidates.push(format!("CHANGES · {scope_short} ({total})"));
                }
                candidates.push(format!("CHANGES ({total})"));

                let title_galley = candidates
                    .iter()
                    .find_map(|cand| {
                        let g = shape_title(ui, cand);
                        (g.size().x <= title_budget).then_some(g)
                    })
                    .unwrap_or_else(|| {
                        let fallback = candidates.last().map(String::as_str).unwrap_or("");
                        WidgetText::from(
                            design::mono_bold(fallback, 10.5_f32)
                                .extra_letter_spacing(0.85_f32)
                                .color(p.muted),
                        )
                        .into_galley(
                            ui,
                            Some(TextWrapMode::Truncate),
                            title_budget,
                            TextStyle::Small,
                        )
                    });
                let tsz = title_galley.size();
                let (tr, _) =
                    ui.allocate_exact_size(vec2(tsz.x, DELTA_HEADER_H), Sense::hover());
                ui.painter().galley(
                    pos2(tr.left(), tr.center().y - tsz.y * 0.5_f32),
                    title_galley,
                    p.muted,
                );

                if show_inline_persona_clear
                    && ui.available_width() >= 22.0_f32
                    && paint_delta_chip_btn(
                        ui,
                        "×",
                        "Clear persona filter and show all personas",
                        p.accent,
                        true,
                        true,
                        allow_tooltips,
                        p,
                        dark,
                    )
                {
                    clear_persona_filter = true;
                }
            },
            |ui| {
                // `egui::Sides` right closure lays out right-to-left: add rightmost widgets FIRST.
                ui.spacing_mut().item_spacing.x = 4.0_f32;

                // Rightmost: `[← Stage graph]` button
                let back_label = if compact_controls {
                    "Graph"
                } else {
                    "Stage graph"
                };
                if paint_delta_icon_chip_btn(
                    ui,
                    DeltaChipIcon::BackArrow,
                    Some(back_label),
                    false,
                    "Return to 3-column Stage graph (Esc)",
                    p.accent,
                    true,
                    true,
                    allow_tooltips,
                    p,
                    dark,
                ) {
                    delta_view.collapse();
                }

                ui.add_space(2.0_f32);

                // P0-5 Honest Follow-Tail Toggle: `Follow latest`
                // Emerald breathing pulse dot ONLY when `any_live`; muted paused state when studio is paused!
                let follow_breath = if animating && any_live && delta_view.follow_live && time.is_finite() {
                    design::organic_breath(time, 3.0_f64, 0.0_f64)
                } else {
                    0.45_f32
                };
                let follow_live_lit = delta_view.follow_live && any_live;
                let follow_tone = if follow_live_lit { p.green } else { p.muted };
                let follow_label = if ultra_compact {
                    "Follow"
                } else {
                    "Follow latest"
                };
                let follow_tip = if follow_live_lit {
                    "Following latest revisions live (click to lock step)"
                } else if delta_view.follow_live {
                    "Following latest revision · studio paused (auto-advances when work resumes)"
                } else {
                    "Jump to latest revision and follow new updates"
                };
                if paint_delta_icon_chip_btn(
                    ui,
                    DeltaChipIcon::LiveDot {
                        following: delta_view.follow_live,
                        live: any_live,
                        breath: follow_breath,
                    },
                    Some(follow_label),
                    false,
                    follow_tip,
                    follow_tone,
                    follow_live_lit,
                    true,
                    allow_tooltips,
                    p,
                    dark,
                ) {
                    delta_view.follow_live = !delta_view.follow_live;
                    if delta_view.follow_live {
                        delta_view.playing = false;
                        if total > 0 {
                            *selected_idx = total.saturating_sub(1);
                            if let Some(rev) = ledger.revisions.get(filtered_indices[*selected_idx])
                            {
                                delta_view.selected_rev_id = Some(rev.id);
                            }
                        }
                    }
                }

                // `[▶ Play]` / `[|| Pause]` — steps chronologically #1 -> #N
                let play_icon = if delta_view.playing {
                    DeltaChipIcon::Pause
                } else {
                    DeltaChipIcon::Play
                };
                let play_label = if compact_controls {
                    None
                } else if delta_view.playing {
                    Some("Pause")
                } else {
                    Some("Play")
                };
                if paint_delta_icon_chip_btn(
                    ui,
                    play_icon,
                    play_label,
                    false,
                    if delta_view.playing {
                        "Pause chronological diff playback"
                    } else {
                        "Auto-advance chronological diffs #1 → latest every 1.5s"
                    },
                    p.amber,
                    delta_view.playing,
                    total > 1,
                    allow_tooltips,
                    p,
                    dark,
                ) {
                    if delta_view.playing {
                        delta_view.playing = false;
                    } else if total > 1 {
                        delta_view.playing = true;
                        delta_view.follow_live = false;
                        delta_view.last_step_at = ui_now;
                        if selected_idx.saturating_add(1) >= total {
                            *selected_idx = 0;
                            if let Some(rev) = ledger.revisions.get(filtered_indices[0]) {
                                delta_view.selected_rev_id = Some(rev.id);
                            }
                        }
                    }
                }

                ui.add_space(2.0_f32);

                // P0-2 Chronology: `[Next >]` advances to NEWER revision (`selected_idx + 1`),
                // DISABLED on latest (`Step #4 of 4`).
                let can_newer = total > 0 && selected_idx.saturating_add(1) < total;
                if paint_delta_icon_chip_btn(
                    ui,
                    DeltaChipIcon::StepNext,
                    (!compact_controls).then_some("Next"),
                    true,
                    "Newer revision (→)",
                    p.muted,
                    false,
                    can_newer,
                    allow_tooltips,
                    p,
                    dark,
                ) && can_newer
                {
                    *selected_idx = selected_idx.saturating_add(1);
                    if let Some(rev) = ledger.revisions.get(filtered_indices[*selected_idx]) {
                        delta_view.selected_rev_id = Some(rev.id);
                    }
                    delta_view.follow_live = false;
                    delta_view.playing = false;
                }

                // Chronological readout (`Step #4 of 4` when standard, `#{k}/{n}` when compact)
                let step_txt = if total == 0 {
                    "Step #0 of 0".to_owned()
                } else {
                    let chrono_step = *selected_idx + 1;
                    if ultra_compact {
                        format!("#{chrono_step}/{total}")
                    } else {
                        format!("Step #{chrono_step} of {total}")
                    }
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(step_txt)
                            .monospace()
                            .size(10.0_f32)
                            .color(p.muted),
                    )
                    .extend()
                    .selectable(false),
                );

                // P0-2 Chronology: `[< Prev]` steps back to OLDER revision (`selected_idx - 1`),
                // ENABLED on latest (`Step #4 of 4`).
                let can_older = total > 0 && *selected_idx > 0;
                if paint_delta_icon_chip_btn(
                    ui,
                    DeltaChipIcon::StepPrev,
                    (!compact_controls).then_some("Prev"),
                    false,
                    "Older revision (←)",
                    p.muted,
                    false,
                    can_older,
                    allow_tooltips,
                    p,
                    dark,
                ) && can_older
                {
                    *selected_idx = selected_idx.saturating_sub(1);
                    if let Some(rev) = ledger.revisions.get(filtered_indices[*selected_idx]) {
                        delta_view.selected_rev_id = Some(rev.id);
                    }
                    delta_view.follow_live = false;
                    delta_view.playing = false;
                }
            },
        );

    if clear_persona_filter {
        delta_view.persona_filter = None;
        delta_view.file_filter = None;
        delta_view.playing = false;
    }
}

const DELTA_CHIP_PAD_X: f32 = 14.0_f32;
const DELTA_CHIP_ICON_W: f32 = 8.0_f32;
const DELTA_CHIP_ICON_GAP: f32 = 4.5_f32;

#[derive(Clone, Copy)]
enum DeltaChipIcon {
    LiveDot {
        following: bool,
        live: bool,
        breath: f32,
    },
    Play,
    Pause,
    StepPrev,
    StepNext,
    BackArrow,
}

fn paint_delta_chip_icon(painter: &egui::Painter, center: Pos2, icon: DeltaChipIcon, ink: Color32) {
    match icon {
        DeltaChipIcon::LiveDot {
            following,
            live,
            breath,
        } => {
            if following && live {
                let safe_breath = if breath.is_finite() {
                    breath.clamp(0.0_f32, 1.0_f32)
                } else {
                    0.45_f32
                };
                let halo_r = 4.2_f32 + 1.2_f32 * safe_breath;
                let halo_a = 0.20_f32 + 0.16_f32 * safe_breath;
                painter.circle_filled(center, halo_r, ink.gamma_multiply(halo_a));
                painter.circle_filled(center, 2.7_f32, ink);
            } else if following {
                // Muted paused follow-tail indicator: calm outer ring + centered muted dot
                painter.circle_stroke(center, 3.0_f32, Stroke::new(1.1_f32, ink.gamma_multiply(0.75_f32)));
                painter.circle_filled(center, 1.4_f32, ink.gamma_multiply(0.75_f32));
            } else {
                painter.circle_stroke(center, 2.65_f32, Stroke::new(1.25_f32, ink));
            }
        }
        DeltaChipIcon::Play => {
            painter.add(Shape::convex_polygon(
                vec![
                    pos2(center.x - 2.3_f32, center.y - 3.3_f32),
                    pos2(center.x + 3.2_f32, center.y),
                    pos2(center.x - 2.3_f32, center.y + 3.3_f32),
                ],
                ink,
                Stroke::NONE,
            ));
        }
        DeltaChipIcon::Pause => {
            let bar_h = 6.6_f32;
            let bar_w = 1.9_f32;
            let left_bar = Rect::from_center_size(pos2(center.x - 1.85_f32, center.y), vec2(bar_w, bar_h));
            let right_bar = Rect::from_center_size(pos2(center.x + 1.85_f32, center.y), vec2(bar_w, bar_h));
            painter.rect_filled(left_bar, CornerRadius::same(1), ink);
            painter.rect_filled(right_bar, CornerRadius::same(1), ink);
        }
        DeltaChipIcon::StepPrev => {
            painter.add(Shape::convex_polygon(
                vec![
                    pos2(center.x + 2.2_f32, center.y - 3.2_f32),
                    pos2(center.x - 2.8_f32, center.y),
                    pos2(center.x + 2.2_f32, center.y + 3.2_f32),
                ],
                ink,
                Stroke::NONE,
            ));
        }
        DeltaChipIcon::StepNext => {
            painter.add(Shape::convex_polygon(
                vec![
                    pos2(center.x - 2.2_f32, center.y - 3.2_f32),
                    pos2(center.x + 2.8_f32, center.y),
                    pos2(center.x - 2.2_f32, center.y + 3.2_f32),
                ],
                ink,
                Stroke::NONE,
            ));
        }
        DeltaChipIcon::BackArrow => {
            let st = Stroke::new(1.25_f32, ink);
            painter.line_segment(
                [pos2(center.x - 2.6_f32, center.y), pos2(center.x + 3.4_f32, center.y)],
                st,
            );
            painter.add(Shape::line(
                vec![
                    pos2(center.x - 0.1_f32, center.y - 2.7_f32),
                    pos2(center.x - 3.0_f32, center.y),
                    pos2(center.x - 0.1_f32, center.y + 2.7_f32),
                ],
                st,
            ));
        }
    }
}

fn shape_delta_chip(ui: &Ui, label: &str) -> (Arc<egui::Galley>, f32) {
    let galley = WidgetText::from(design::mono_bold(label, 10.0_f32))
        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
    let w = (galley.size().x.ceil() + DELTA_CHIP_PAD_X).max(22.0_f32);
    (galley, w)
}

#[allow(clippy::too_many_arguments)]
fn paint_delta_chip_btn(
    ui: &mut Ui,
    label: &str,
    tip: &str,
    tone: Color32,
    active: bool,
    enabled: bool,
    allow_tooltips: bool,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let (galley, _) = shape_delta_chip(ui, label);
    paint_delta_chip_btn_impl(
        ui,
        None,
        Some(galley),
        false,
        || tip,
        tone,
        active,
        enabled,
        allow_tooltips,
        p,
        dark,
    )
}

#[allow(clippy::too_many_arguments)]
fn paint_delta_icon_chip_btn(
    ui: &mut Ui,
    icon: DeltaChipIcon,
    label: Option<&str>,
    icon_after: bool,
    tip: &str,
    tone: Color32,
    active: bool,
    enabled: bool,
    allow_tooltips: bool,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let galley = label.map(|txt| shape_delta_chip(ui, txt).0);
    paint_delta_chip_btn_impl(
        ui,
        Some(icon),
        galley,
        icon_after,
        || tip,
        tone,
        active,
        enabled,
        allow_tooltips,
        p,
        dark,
    )
}

#[allow(clippy::too_many_arguments)]
fn paint_delta_chip_btn_galley<T: Into<WidgetText>>(
    ui: &mut Ui,
    galley: Arc<egui::Galley>,
    tip_fn: impl FnOnce() -> T,
    tone: Color32,
    active: bool,
    enabled: bool,
    allow_tooltips: bool,
    p: theme::Palette,
    dark: bool,
) -> bool {
    paint_delta_chip_btn_impl(
        ui,
        None,
        Some(galley),
        false,
        tip_fn,
        tone,
        active,
        enabled,
        allow_tooltips,
        p,
        dark,
    )
}

#[allow(clippy::too_many_arguments)]
fn paint_delta_chip_btn_impl<T: Into<WidgetText>>(
    ui: &mut Ui,
    icon: Option<DeltaChipIcon>,
    galley: Option<Arc<egui::Galley>>,
    icon_after: bool,
    tip_fn: impl FnOnce() -> T,
    tone: Color32,
    active: bool,
    enabled: bool,
    allow_tooltips: bool,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let max_chip_h = DELTA_HEADER_H.max(20.0_f32);
    let (desired_w, desired_h) = match (icon, galley.as_ref()) {
        (Some(_), Some(g)) => {
            let sz = g.size();
            let raw_w = 7.5_f32 + DELTA_CHIP_ICON_W + DELTA_CHIP_ICON_GAP + sz.x + 8.0_f32;
            let w = if raw_w.is_finite() {
                raw_w.ceil().max(22.0_f32)
            } else {
                22.0_f32
            };
            let raw_h = sz.y.ceil() + 7.0_f32;
            let h = if raw_h.is_finite() {
                raw_h.clamp(20.0_f32, max_chip_h)
            } else {
                20.0_f32
            };
            (w, h)
        }
        (Some(_), None) => (22.0_f32, 20.0_f32),
        (None, Some(g)) => {
            let sz = g.size();
            let raw_w = sz.x.ceil() + DELTA_CHIP_PAD_X;
            let w = if raw_w.is_finite() {
                raw_w.max(22.0_f32)
            } else {
                22.0_f32
            };
            let raw_h = sz.y.ceil() + 7.0_f32;
            let h = if raw_h.is_finite() {
                raw_h.clamp(20.0_f32, max_chip_h)
            } else {
                20.0_f32
            };
            (w, h)
        }
        (None, None) => (22.0_f32, 20.0_f32),
    };
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(vec2(desired_w, desired_h), sense);
    let hovered = enabled && resp.hovered();
    let fill = if !enabled {
        if dark {
            p.plinth.lerp_to_gamma(p.field, 0.50_f32)
        } else {
            p.canvas.lerp_to_gamma(p.field, 0.45_f32)
        }
    } else if active {
        p.panel.lerp_to_gamma(tone, if dark { 0.24_f32 } else { 0.14_f32 })
    } else if hovered {
        p.hover
    } else {
        p.field
    };
    let ink = if !enabled {
        p.muted.gamma_multiply(if dark { 0.52_f32 } else { 0.58_f32 })
    } else if active {
        p.ink_on(tone, fill)
    } else if tone == p.muted {
        if hovered { p.text } else { p.muted }
    } else {
        p.ink_on(tone, fill)
    };
    let stroke_col = if !enabled {
        p.border.gamma_multiply(if dark { 0.50_f32 } else { 0.68_f32 })
    } else if active {
        ink.gamma_multiply(if dark { 0.72_f32 } else { 0.78_f32 })
    } else if hovered {
        p.border.lerp_to_gamma(ink, 0.48_f32)
    } else if dark {
        p.border
    } else {
        light_ui_stroke(p)
    };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(7), fill);
    painter.rect_stroke(
        rect,
        CornerRadius::same(7),
        Stroke::new(if active { 1.0_f32 } else { 0.8_f32 }, stroke_col),
        StrokeKind::Inside,
    );
    match (icon, galley) {
        (Some(ic), Some(g)) => {
            let sz = g.size();
            if icon_after {
                let text_x = rect.left() + 8.0_f32;
                painter.galley(pos2(text_x, rect.center().y - sz.y * 0.5_f32), g, ink);
                let icon_center = pos2(
                    rect.right() - 7.5_f32 - DELTA_CHIP_ICON_W * 0.5_f32,
                    rect.center().y,
                );
                paint_delta_chip_icon(painter, icon_center, ic, ink);
            } else {
                let icon_center = pos2(
                    rect.left() + 7.5_f32 + DELTA_CHIP_ICON_W * 0.5_f32,
                    rect.center().y,
                );
                paint_delta_chip_icon(painter, icon_center, ic, ink);
                let text_x = rect.left() + 7.5_f32 + DELTA_CHIP_ICON_W + DELTA_CHIP_ICON_GAP;
                painter.galley(pos2(text_x, rect.center().y - sz.y * 0.5_f32), g, ink);
            }
        }
        (Some(ic), None) => {
            paint_delta_chip_icon(painter, rect.center(), ic, ink);
        }
        (None, Some(g)) => {
            let sz = g.size();
            painter.galley(
                pos2(rect.center().x - sz.x * 0.5_f32, rect.center().y - sz.y * 0.5_f32),
                g,
                ink,
            );
        }
        (None, None) => {}
    }
    let mut resp = if enabled {
        resp.on_hover_cursor(CursorIcon::PointingHand)
    } else {
        resp
    };
    if resp.hovered() && allow_tooltips {
        resp = resp.on_hover_text(tip_fn());
    }
    resp.clicked() && enabled
}

/// P0-4: Clean zero-clipping code/document/metrics/metadata filmstrip thumbnail with strict
/// `.truncate()` wrapping and `6px` bottom clearance above a `3px` emerald/crimson diff bar.
#[allow(clippy::too_many_arguments)]
fn paint_filmstrip_code_or_meta_thumb(
    ui: &Ui,
    rect: Rect,
    rev: &FileRevision,
    delta: Option<&DeltaResult>,
    p: theme::Palette,
    dark: bool,
) {
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    let border = if dark {
        p.hairline.lerp_to_gamma(p.border, 0.35_f32)
    } else {
        light_ui_stroke(p)
    };
    painter.rect(
        rect,
        CornerRadius::same(4),
        p.plinth,
        Stroke::new(0.8_f32, border),
        StrokeKind::Inside,
    );

    // Bottom 3px emerald/crimson proportional diff bar
    const BAR_H: f32 = 3.0_f32;
    const CLEARANCE_ABOVE_BAR: f32 = 6.0_f32;
    let bar_rect = Rect::from_min_max(
        pos2(rect.left() + 1.0_f32, rect.bottom() - BAR_H - 1.0_f32),
        pos2(rect.right() - 1.0_f32, rect.bottom() - 1.0_f32),
    );
    let bar_w = if bar_rect.width().is_finite() {
        bar_rect.width().max(1.0_f32)
    } else {
        1.0_f32
    };
    if let Some((added, removed)) = revision_line_counts(delta) {
        let sum = added.saturating_add(removed).max(1) as f32;
        let raw_add_w = (bar_w * (added as f32 / sum)).round();
        let add_w = if raw_add_w.is_finite() {
            raw_add_w.clamp(0.0_f32, bar_w)
        } else {
            0.0_f32
        };
        let rem_w = (bar_w - add_w).max(0.0_f32);
        if added > 0 && add_w > 0.5_f32 {
            painter.rect_filled(
                Rect::from_min_size(bar_rect.min, vec2(add_w, BAR_H)),
                CornerRadius::ZERO,
                p.green.gamma_multiply(if dark { 0.85_f32 } else { 0.90_f32 }),
            );
        }
        if removed > 0 && rem_w > 0.5_f32 {
            painter.rect_filled(
                Rect::from_min_size(pos2(bar_rect.left() + add_w, bar_rect.top()), vec2(rem_w, BAR_H)),
                CornerRadius::ZERO,
                p.coral.gamma_multiply(if dark { 0.85_f32 } else { 0.90_f32 }),
            );
        }
    } else if let Some(DeltaVisual::Archive(a)) = delta.map(|d| &d.visual) {
        let add = a.added.len();
        let rem = a.removed.len();
        let sum = add
            .saturating_add(rem)
            .saturating_add(a.modified.len())
            .max(1) as f32;
        let raw_add_w = bar_w * (add as f32 / sum);
        let add_w = if raw_add_w.is_finite() {
            raw_add_w.clamp(0.0_f32, bar_w)
        } else {
            0.0_f32
        };
        let raw_mod_w = bar_w * (a.modified.len() as f32 / sum);
        let mod_w = if raw_mod_w.is_finite() {
            raw_mod_w.clamp(0.0_f32, (bar_w - add_w).max(0.0_f32))
        } else {
            0.0_f32
        };
        let rem_w = (bar_w - add_w - mod_w).max(0.0_f32);
        if add_w > 0.5_f32 {
            painter.rect_filled(Rect::from_min_size(bar_rect.min, vec2(add_w, BAR_H)), CornerRadius::ZERO, p.green);
        }
        if mod_w > 0.5_f32 {
            painter.rect_filled(Rect::from_min_size(pos2(bar_rect.left() + add_w, bar_rect.top()), vec2(mod_w, BAR_H)), CornerRadius::ZERO, p.amber);
        }
        if rem_w > 0.5_f32 {
            painter.rect_filled(Rect::from_min_size(pos2(bar_rect.left() + add_w + mod_w, bar_rect.top()), vec2(rem_w, BAR_H)), CornerRadius::ZERO, p.coral);
        }
    } else if is_metadata_or_identical_revision(rev, delta) {
        painter.rect_filled(
            bar_rect,
            CornerRadius::ZERO,
            p.amber.gamma_multiply(if dark { 0.45_f32 } else { 0.78_f32 }),
        );
    } else {
        painter.rect_filled(
            bar_rect,
            CornerRadius::ZERO,
            p.teal.gamma_multiply(if dark { 0.45_f32 } else { 0.78_f32 }),
        );
    }

    // Collect up to 3 preview lines strictly above `bar_rect.top() - 6.0px`
    let mut lines: Vec<(String, Color32)> = Vec::with_capacity(3);
    let pick_hunks = |hunks: &[CodeHunkLine], out: &mut Vec<(String, Color32)>| {
        for h in hunks.iter().filter(|h| h.kind != 0) {
            if out.len() >= 3 {
                break;
            }
            let trimmed = h.text.trim();
            if trimmed.is_empty() {
                continue;
            }
            let (prefix, col) = if h.kind > 0 {
                ("+ ", p.ink_on(p.green, p.plinth))
            } else {
                ("− ", p.ink_on(p.coral, p.plinth))
            };
            out.push((format!("{prefix}{trimmed}"), col));
        }
        if out.is_empty() {
            for h in hunks.iter().take(3) {
                let trimmed = h.text.trim();
                if !trimmed.is_empty() {
                    out.push((trimmed.to_owned(), p.muted));
                }
            }
        }
    };

    match delta.map(|d| &d.visual) {
        Some(DeltaVisual::Code(c)) => pick_hunks(&c.hunks, &mut lines),
        Some(DeltaVisual::Document(doc)) => {
            pick_hunks(&doc.hunks, &mut lines);
            if lines.is_empty() {
                for sec in doc.added_sections.iter().take(2) {
                    lines.push((format!("+ {sec}"), p.ink_on(p.green, p.plinth)));
                }
                for sec in doc.modified_sections.iter().take(3usize.saturating_sub(lines.len())) {
                    lines.push((format!("~ {sec}"), p.ink_on(p.amber, p.plinth)));
                }
            }
        }
        Some(DeltaVisual::RichPreview(r)) => {
            if let Some(h) = &r.secondary_hunks {
                pick_hunks(&h.hunks, &mut lines);
            } else if !r.detail.trim().is_empty() {
                lines.push((r.detail.trim().to_owned(), p.muted));
            }
        }
        Some(DeltaVisual::Metrics(m)) => {
            for row in m.rows.iter().take(3) {
                let col = match row.kind {
                    ChangeKind::Created => p.ink_on(p.green, p.plinth),
                    ChangeKind::Retired => p.ink_on(p.coral, p.plinth),
                    _ => p.ink_on(p.amber, p.plinth),
                };
                lines.push((format!("{}: {} → {}", row.key, row.before, row.after), col));
            }
        }
        Some(DeltaVisual::Archive(a)) => {
            for path in a.added.iter().take(2) {
                lines.push((format!("+ {path}"), p.ink_on(p.green, p.plinth)));
            }
            for path in a.modified.iter().take(3usize.saturating_sub(lines.len())) {
                lines.push((format!("~ {path}"), p.ink_on(p.amber, p.plinth)));
            }
            for path in a.removed.iter().take(3usize.saturating_sub(lines.len())) {
                lines.push((format!("− {path}"), p.ink_on(p.coral, p.plinth)));
            }
        }
        _ => {
            let tag = if is_byte_identical_revision(rev) {
                format!("Byte-identical · {}", short_digest(&rev.current.blob_digest))
            } else {
                revision_headline(rev, delta)
            };
            lines.push((tag, p.ink_on(p.amber, p.plinth)));
            let desc = rev.description.trim();
            if !desc.is_empty() && !desc.eq_ignore_ascii_case("Unchanged") {
                lines.push((desc.to_owned(), p.muted));
            } else if let Some(b) = rev.current.bytes {
                lines.push((format!("{} · {}", compact_bytes(b), rev.rev_badge()), p.muted));
            }
        }
    }

    if lines.is_empty() {
        lines.push((revision_headline(rev, delta), p.muted));
    }

    let text_x = rect.left() + 5.0_f32;
    let text_max_w = (rect.width() - 10.0_f32).max(20.0_f32);
    let lines_top = rect.top() + 3.5_f32;
    let lines_bottom = (bar_rect.top() - CLEARANCE_ABOVE_BAR).max(lines_top + 10.0_f32);
    let line_h = 11.0_f32;
    let lines_clip = Rect::from_min_max(
        pos2(rect.left() + 2.0_f32, rect.top() + 1.0_f32),
        pos2(rect.right() - 2.0_f32, lines_bottom),
    )
    .intersect(ui.clip_rect());
    let text_painter = ui.painter().with_clip_rect(lines_clip);

    for (idx, (txt, col)) in lines.into_iter().take(3).enumerate() {
        let y = lines_top + (idx as f32) * line_h;
        if y + 9.0_f32 > lines_bottom {
            break;
        }
        let g = WidgetText::from(RichText::new(txt).monospace().size(9.0_f32).color(col))
            .into_galley(ui, Some(TextWrapMode::Truncate), text_max_w, TextStyle::Small);
        text_painter.galley(pos2(text_x, y), g, col);
    }
}

#[derive(Clone, Copy, Debug)]
struct FilmstripWindow {
    start_idx: usize,
    visible_count: usize,
    hidden_left: usize,
    hidden_right: usize,
    card_w: f32,
    left_rail_reserved: f32,
}

#[derive(Clone, Copy, Debug)]
struct FilmstripWindowSpec {
    total: usize,
    avail_w: f32,
    desired_start: usize,
    anchor_to_end: bool,
    min_card_w: f32,
    max_card_w: f32,
    gap: f32,
    edge_pad_x: f32,
    left_rail_w: f32,
    right_rail_w: f32,
}

/// Compute an exact integer whole-card window for the delta filmstrip that reserves
/// non-overlapping left/right rail width when overflowing and sizes ONLY whole cards
/// that fit 100% unclipped inside the remaining card viewport.
fn solve_filmstrip_window(spec: FilmstripWindowSpec) -> FilmstripWindow {
    if spec.total == 0 {
        return FilmstripWindow {
            start_idx: 0,
            visible_count: 0,
            hidden_left: 0,
            hidden_right: 0,
            card_w: 0.0_f32,
            left_rail_reserved: 0.0_f32,
        };
    }
    let gap = if spec.gap.is_finite() {
        spec.gap.max(0.0_f32)
    } else {
        DELTA_STEP_GAP
    };
    let min_w = if spec.min_card_w.is_finite() {
        spec.min_card_w.max(1.0_f32)
    } else {
        160.0_f32
    };
    let max_w = if spec.max_card_w.is_finite() {
        spec.max_card_w.max(min_w)
    } else {
        280.0_f32.max(min_w)
    };
    let avail_w = if spec.avail_w.is_finite() {
        spec.avail_w.max(1.0_f32)
    } else {
        160.0_f32
    };
    let edge_pad_x = if spec.edge_pad_x.is_finite() {
        spec.edge_pad_x.max(0.0_f32)
    } else {
        4.0_f32
    };
    let full_inner_w = (avail_w - edge_pad_x * 2.0_f32).max(1.0_f32);
    let fit_count = |cards_w: f32| -> usize {
        let raw = ((cards_w + gap) / (min_w + gap)).floor();
        let n = if raw.is_finite() {
            raw.max(1.0_f32) as usize
        } else {
            1
        };
        n.max(1).min(spec.total)
    };

    let fit_all = fit_count(full_inner_w);
    if spec.total <= fit_all {
        let vis = spec.total;
        let raw_w = ((full_inner_w - gap * vis.saturating_sub(1) as f32) / vis as f32).floor();
        let card_w = if raw_w.is_finite() {
            raw_w
                .clamp(min_w.min(full_inner_w), max_w)
                .min(full_inner_w)
                .max(1.0_f32)
        } else {
            164.0_f32
        };
        return FilmstripWindow {
            start_idx: 0,
            visible_count: vis,
            hidden_left: 0,
            hidden_right: 0,
            card_w,
            left_rail_reserved: 0.0_f32,
        };
    }

    let left_r = if spec.left_rail_w.is_finite() {
        spec.left_rail_w.max(0.0_f32)
    } else {
        0.0_f32
    };
    let right_r = if spec.right_rail_w.is_finite() {
        spec.right_rail_w.max(0.0_f32)
    } else {
        0.0_f32
    };
    let cards_w_left_only = (full_inner_w - left_r).max(1.0_f32);
    let vis_left_only = fit_count(cards_w_left_only);
    let max_start = spec.total.saturating_sub(vis_left_only);

    let (start_idx, vis, cards_w, left_rail_reserved) =
        if spec.anchor_to_end || spec.desired_start >= max_start {
            (max_start, vis_left_only, cards_w_left_only, left_r)
        } else if spec.desired_start == 0 {
            let cards_w_right_only = (full_inner_w - right_r).max(1.0_f32);
            let vis_right_only = fit_count(cards_w_right_only);
            (0, vis_right_only, cards_w_right_only, 0.0_f32)
        } else {
            let cards_w_both = (full_inner_w - left_r - right_r).max(1.0_f32);
            let vis_both = fit_count(cards_w_both);
            (spec.desired_start, vis_both, cards_w_both, left_r)
        };

    let raw_w = ((cards_w - gap * vis.saturating_sub(1) as f32) / vis as f32).floor();
    let card_w = if raw_w.is_finite() {
        raw_w.clamp(1.0_f32, cards_w.max(1.0_f32))
    } else {
        164.0_f32
    };
    let hidden_left = start_idx;
    let hidden_right = spec.total.saturating_sub(start_idx.saturating_add(vis));
    FilmstripWindow {
        start_idx,
        visible_count: vis,
        hidden_left,
        hidden_right,
        card_w,
        left_rail_reserved: if hidden_left > 0 {
            left_rail_reserved
        } else {
            0.0_f32
        },
    }
}

fn measure_filmstrip_rail_w(ui: &Ui, label: &str) -> f32 {
    let g = WidgetText::from(design::mono_bold(label, 9.8_f32)).into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    let pill_w = (g.size().x + 14.0_f32).ceil();
    if pill_w.is_finite() {
        (6.0_f32 + pill_w + 6.0_f32).max(48.0_f32)
    } else {
        56.0_f32
    }
}

fn consume_filmstrip_hwheel_step(
    ui: &Ui,
    strip_rect: Rect,
    acc_id: egui::Id,
    can_left: bool,
    can_right: bool,
) -> isize {
    if (!can_left && !can_right)
        || !strip_rect.is_finite()
        || !strip_rect.is_positive()
        || !ui.rect_contains_pointer(strip_rect)
    {
        return 0;
    }
    let dx = ui.input(|i| {
        if i.smooth_scroll_delta.x.abs() >= 0.1_f32 {
            i.smooth_scroll_delta.x
        } else if i.modifiers.shift && i.smooth_scroll_delta.y.abs() >= 0.1_f32 {
            i.smooth_scroll_delta.y
        } else {
            0.0_f32
        }
    });
    if !dx.is_finite() || dx.abs() < 0.1_f32 {
        return 0;
    }
    let prev_acc = ui
        .ctx()
        .data(|d| d.get_temp::<f32>(acc_id).unwrap_or(0.0_f32));
    let mut acc = if prev_acc.is_finite() {
        prev_acc - dx
    } else {
        -dx
    };
    const STEP_PX: f32 = 36.0_f32;
    let mut step: isize = 0;
    while acc >= STEP_PX {
        step += 1;
        acc -= STEP_PX;
    }
    while acc <= -STEP_PX {
        step -= 1;
        acc += STEP_PX;
    }
    if (!can_right && acc > 0.0_f32) || (!can_left && acc < 0.0_f32) {
        acc = 0.0_f32;
    }
    ui.ctx().data_mut(|d| d.insert_temp(acc_id, acc));
    step
}

#[allow(clippy::too_many_arguments)]
fn paint_delta_filmstrip(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    delta_view: &mut StageDeltaView,
    filtered_indices: &[usize],
    selected_idx: &mut usize,
    surface_w: f32,
    p: theme::Palette,
    dark: bool,
) {
    let total = filtered_indices.len();
    let frame_margin = Margin::symmetric(6, 4);
    let raw_inner_w = surface_w - f32::from(frame_margin.left + frame_margin.right) - 2.0_f32;
    let inner_w = if raw_inner_w.is_finite() {
        raw_inner_w.max(160.0_f32)
    } else {
        160.0_f32
    };
    let scroll_h = DELTA_STEP_H;
    let edge_pad_x = 4.0_f32;

    // P1-2: Reserve dedicated non-overlapping left/right overflow rail slots so
    // `‹ +N` / `+M more ›` pills never overlap any card border or diff preview text,
    // and size strictly whole cards that render 100% unclipped.
    let max_hidden = total.saturating_sub(1).max(1);
    let left_rail_lbl = format!("‹ +{max_hidden}");
    let right_rail_lbl = if inner_w < 220.0_f32 {
        format!("+{max_hidden} ›")
    } else {
        format!("+{max_hidden} more ›")
    };
    let left_rail_w = measure_filmstrip_rail_w(ui, &left_rail_lbl);
    let right_rail_w = measure_filmstrip_rail_w(ui, &right_rail_lbl);

    let win_id = egui::Id::new((
        "stage-delta-filmstrip-win-start",
        delta_view.persona_filter.as_deref(),
        delta_view.file_filter.as_deref(),
    ));
    let nudge_id = egui::Id::new((
        "stage-delta-filmstrip-nudge",
        delta_view.persona_filter.as_deref(),
        delta_view.file_filter.as_deref(),
    ));
    let saved_start = ui.ctx().data(|d| d.get_temp::<usize>(win_id).unwrap_or(0));

    let min_card_w = if total <= 4 { 152.0_f32 } else { 172.0_f32 };
    let solve = |desired_start: usize, anchor_to_end: bool| {
        solve_filmstrip_window(FilmstripWindowSpec {
            total,
            avail_w: inner_w,
            desired_start,
            anchor_to_end,
            min_card_w,
            max_card_w: 280.0_f32,
            gap: DELTA_STEP_GAP,
            edge_pad_x,
            left_rail_w,
            right_rail_w,
        })
    };

    let active_rev_id = filtered_indices
        .get(*selected_idx)
        .and_then(|&idx| ledger.revisions.get(idx))
        .map(|r| r.id);
    let selection_changed =
        !state.last_filmstrip_expanded || state.last_filmstrip_rev_id != active_rev_id;

    let mut desired_start = saved_start;
    let mut anchor_to_end = false;
    let mut ensure_sel: Option<usize> = None;

    if total > 0 {
        if delta_view.follow_live && !delta_view.playing {
            anchor_to_end = true;
            state.last_filmstrip_expanded = true;
            state.last_filmstrip_rev_id = active_rev_id;
        } else if selection_changed {
            state.last_filmstrip_expanded = true;
            state.last_filmstrip_rev_id = active_rev_id;
            let sel = (*selected_idx).min(total.saturating_sub(1));
            ensure_sel = Some(sel);
            let prov = solve(saved_start, false);
            let in_view =
                sel >= prov.start_idx && sel < prov.start_idx.saturating_add(prov.visible_count);
            if !in_view {
                if sel.saturating_add(1) >= total {
                    anchor_to_end = true;
                } else if sel < prov.start_idx {
                    desired_start = sel;
                } else {
                    desired_start = sel
                        .saturating_add(1)
                        .saturating_sub(prov.visible_count.max(1));
                }
            }
        }
    }

    let mut win = solve(desired_start, anchor_to_end);
    if let Some(sel) = ensure_sel {
        let vis_end = win.start_idx.saturating_add(win.visible_count);
        if sel >= vis_end {
            win = solve(sel, sel.saturating_add(1) >= total);
        } else if sel < win.start_idx {
            win = solve(sel, false);
        }
    }

    // Recessed filmstrip tray with crisp border + full-width author-hue scrubber
    egui::Frame::new()
        .fill(p.plinth)
        .stroke(Stroke::new(
            0.85_f32,
            if dark { p.hairline } else { light_ui_stroke(p) },
        ))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(frame_margin)
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.set_min_height((DELTA_FILMSTRIP_H - 10.0_f32).max(scroll_h + DELTA_SCRUBBER_H));
            ui.spacing_mut().item_spacing.y = 4.0_f32;

            let (row_rect, _) = ui.allocate_exact_size(vec2(inner_w, scroll_h), Sense::hover());
            let step_w = win.card_w;
            let stride = step_w + DELTA_STEP_GAP;
            let cards_left = row_rect.left() + edge_pad_x + win.left_rail_reserved;

            let mut next_start: Option<usize> =
                (win.start_idx != saved_start).then_some(win.start_idx);
            let mut manual_nav = false;

            for slot_i in 0..win.visible_count {
                let i = win.start_idx.saturating_add(slot_i);
                if i >= total {
                    break;
                }
                let Some(rev) = ledger.revisions.get(filtered_indices[i]) else {
                    continue;
                };
                // Chronological left-to-right numbering: `#1 -> #2 -> #3 -> #4`
                let chrono_step = i + 1;
                let card_x = cards_left + (slot_i as f32) * stride;
                let card_rect = Rect::from_min_size(
                    pos2(card_x, row_rect.top()),
                    vec2(step_w, DELTA_STEP_H),
                );
                let is_selected = i == *selected_idx;
                let person_col = if rev.persona_id.is_empty() {
                    p.teal
                } else {
                    view.color(&rev.persona_id)
                };
                let hovered = ui.rect_contains_pointer(card_rect);
                let card_fill = if is_selected {
                    p.panel.lerp_to_gamma(
                        person_col,
                        if dark { 0.16_f32 } else { 0.09_f32 },
                    )
                } else if hovered {
                    p.panel.lerp_to_gamma(p.hover, if dark { 0.50_f32 } else { 0.55_f32 })
                } else {
                    p.panel
                };
                let card_border = if is_selected {
                    p.ink_on(person_col, card_fill)
                } else if hovered {
                    let base_border = if dark { p.border } else { light_ui_stroke(p) };
                    base_border.lerp_to_gamma(p.ink_on(person_col, card_fill), 0.5_f32)
                } else if dark {
                    p.border
                } else {
                    light_ui_stroke(p)
                };

                let painter = ui.painter().with_clip_rect(card_rect.intersect(ui.clip_rect()));
                painter.rect_filled(card_rect, CornerRadius::same(7), card_fill);
                painter.rect_stroke(
                    card_rect,
                    CornerRadius::same(7),
                    Stroke::new(if is_selected { 1.45_f32 } else { 0.85_f32 }, card_border),
                    StrokeKind::Inside,
                );

                // Row 1 (top 20px): `#k · rev_badge` | full untruncated clock `HH:MM`
                let row1_cy = card_rect.top() + 10.0_f32;
                let time_txt = clock(rev.created);
                let time_g = WidgetText::from(
                    RichText::new(&time_txt)
                        .monospace()
                        .size(9.8_f32)
                        .color(p.muted),
                )
                .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
                let time_w = time_g.size().x.ceil();
                let time_h = time_g.size().y;
                let left_max = (step_w - 14.0_f32 - time_w - 6.0_f32).max(40.0_f32);
                let step_hdr = format!("#{chrono_step} · {}", rev.rev_badge());
                let step_col = if is_selected {
                    p.ink_on(person_col, card_fill)
                } else {
                    p.muted
                };
                let hdr_g = WidgetText::from(
                    design::mono_bold(&step_hdr, 9.8_f32).color(step_col),
                )
                .into_galley(ui, Some(TextWrapMode::Truncate), left_max, TextStyle::Small);
                let hdr_h = hdr_g.size().y;
                painter.galley(
                    pos2(card_rect.left() + 6.0_f32, row1_cy - hdr_h * 0.5_f32),
                    hdr_g,
                    step_col,
                );
                painter.galley(
                    pos2(card_rect.right() - 6.0_f32 - time_w, row1_cy - time_h * 0.5_f32),
                    time_g,
                    p.muted,
                );

                // Row 2 (middle responsive width × 46px): visual media thumb OR zero-clipping code/meta thumb
                let thumb_rect = Rect::from_min_size(
                    pos2(card_rect.left() + 6.0_f32, card_rect.top() + 20.0_f32),
                    vec2((step_w - 12.0_f32).max(40.0_f32), 46.0_f32),
                );
                let delta = delta_service.get_or_request_for_rev(rev, Priority::Visible);
                if delta_is_visual(delta.as_deref()) {
                    delta_ui::paint_delta_mini_thumb(
                        ui,
                        thumb_rect,
                        rev,
                        delta.as_deref(),
                        delta_service,
                        person_col,
                        p,
                        dark,
                    );
                } else {
                    paint_filmstrip_code_or_meta_thumb(
                        ui,
                        thumb_rect,
                        rev,
                        delta.as_deref(),
                        p,
                        dark,
                    );
                }

                // Row 3 (bottom 20px): persona dot + filename | right-aligned untruncated diff stat
                let row3_cy = card_rect.bottom() - 10.5_f32;
                let dot_col = p.ink_on(person_col, card_fill);
                painter.circle_filled(pos2(card_rect.left() + 8.5_f32, row3_cy), 2.3_f32, dot_col);

                let mut right_edge = card_rect.right() - 6.0_f32;
                if let Some((added, removed)) = revision_line_counts(delta.as_deref()) {
                    let add_col = p.ink_on(p.green, card_fill);
                    let rem_col = p.ink_on(p.coral, card_fill);
                    if removed > 0 {
                        let rg = WidgetText::from(
                            design::mono_bold(format!("−{removed}"), 9.2_f32).color(rem_col),
                        )
                        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
                        let rw = rg.size().x.ceil();
                        painter.galley(pos2(right_edge - rw, row3_cy - rg.size().y * 0.5_f32), rg, rem_col);
                        right_edge -= rw + 4.0_f32;
                    }
                    if added > 0 {
                        let ag = WidgetText::from(
                            design::mono_bold(format!("+{added}"), 9.2_f32).color(add_col),
                        )
                        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
                        let aw = ag.size().x.ceil();
                        painter.galley(pos2(right_edge - aw, row3_cy - ag.size().y * 0.5_f32), ag, add_col);
                        right_edge -= aw + 5.0_f32;
                    }
                } else if let Some((stat_txt, stat_tone)) =
                    revision_compact_stat(rev, delta.as_deref(), p)
                {
                    let stat_ink = if stat_tone == p.muted {
                        p.muted
                    } else {
                        p.ink_on(stat_tone, card_fill)
                    };
                    let sg = WidgetText::from(design::mono_bold(&stat_txt, 9.0_f32).color(stat_ink))
                        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
                    let sw = sg.size().x.ceil();
                    if right_edge - sw - (card_rect.left() + 14.0_f32) >= 40.0_f32 {
                        painter.galley(pos2(right_edge - sw, row3_cy - sg.size().y * 0.5_f32), sg, stat_ink);
                        right_edge -= sw + 5.0_f32;
                    }
                }

                let name_x = card_rect.left() + 14.0_f32;
                let name_max_w = (right_edge - name_x).max(24.0_f32);
                let fitted_name = theme::elide_filename_to_width(
                    ui,
                    rev.short_name(),
                    name_max_w,
                    |s| {
                        if is_selected {
                            design::semibold(s, 10.2_f32).color(p.text)
                        } else {
                            design::medium(s, 10.2_f32).color(p.text)
                        }
                    },
                );
                let name_rt = if is_selected {
                    design::semibold(fitted_name.as_ref(), 10.2_f32).color(p.text)
                } else {
                    design::medium(fitted_name.as_ref(), 10.2_f32).color(p.text)
                };
                let name_g = WidgetText::from(name_rt).into_galley(
                    ui,
                    Some(TextWrapMode::Truncate),
                    name_max_w,
                    TextStyle::Small,
                );
                painter.galley(
                    pos2(name_x, row3_cy - name_g.size().y * 0.5_f32),
                    name_g,
                    p.text,
                );

                // Clickable step interaction (lazy hover tooltip — zero idle formatting)
                let mut resp = ui
                    .interact(
                        card_rect,
                        ui.id().with(("delta-filmstrip-step", rev.id)),
                        Sense::click(),
                    )
                    .on_hover_cursor(CursorIcon::PointingHand);
                if resp.hovered() && tooltips_allowed(ui, view) {
                    let who = if rev.persona_id.is_empty() {
                        "Workspace"
                    } else {
                        view.model.label(&rev.persona_id)
                    };
                    let source_desc = match &rev.source {
                        RevisionSource::Workspace { .. } => "Workspace",
                        RevisionSource::Asset { .. } => "Asset",
                    };
                    let headline = revision_headline(rev, delta.as_deref());
                    let tip = format!(
                        "#{chrono_step} {} ({} · {source_desc})\nBy {who} · {time_txt}\n{headline}",
                        rev.current.path,
                        rev.rev_badge(),
                    );
                    resp = resp.on_hover_text(tip);
                }
                if resp.clicked() {
                    *selected_idx = i;
                    delta_view.selected_rev_id = Some(rev.id);
                    delta_view.follow_live = false;
                    delta_view.playing = false;
                    state.last_filmstrip_rev_id = Some(rev.id);
                }
            }

            if (win.hidden_left > 0 || win.hidden_right > 0)
                && row_rect.is_finite()
                && row_rect.is_positive()
            {
                let v_stride = row_rect.width() / (win.visible_count.max(1) as f32);
                let ctrl_offset_x = (win.start_idx as f32) * v_stride;
                let ctrl_content_w = (total as f32) * v_stride;
                let ctrl_clip = row_rect
                    .expand2(vec2(2.0_f32, 2.0_f32))
                    .intersect(ui.clip_rect());
                let mut rail_ui = ui.new_child(
                    UiBuilder::new()
                        .id_salt("stage-delta-filmstrip-rails")
                        .max_rect(row_rect),
                );
                rail_ui.set_clip_rect(ctrl_clip);
                paint_hscroll_overflow_controls(
                    &mut rail_ui,
                    HScrollOverflowSpec {
                        viewport: row_rect,
                        offset_x: ctrl_offset_x,
                        content_w: ctrl_content_w,
                        item_count: total,
                        card_w: v_stride,
                        gap: 0.0_f32,
                        edge_pad_x: 0.0_f32,
                        nudge_id,
                        tone: p.teal,
                        bg: p.plinth,
                        top_lane_h: None,
                    },
                    p,
                    dark,
                );
                if let Some(next_off) = ui.ctx().data_mut(|d| d.remove_temp::<f32>(nudge_id)) {
                    if next_off.is_finite() && v_stride > 0.0_f32 {
                        let target_start = if next_off < ctrl_offset_x - 1.0_f32 {
                            let step = solve(win.start_idx.saturating_sub(1), false)
                                .visible_count
                                .max(1);
                            win.start_idx.saturating_sub(step)
                        } else if next_off > ctrl_offset_x + 1.0_f32 {
                            win.start_idx.saturating_add(win.visible_count.max(1))
                        } else {
                            (next_off / v_stride).round().max(0.0_f32) as usize
                        };
                        next_start = Some(target_start.min(total.saturating_sub(1)));
                        manual_nav = true;
                    }
                }
            }

            let wheel_step = consume_filmstrip_hwheel_step(
                ui,
                row_rect,
                win_id.with("wheel"),
                win.hidden_left > 0,
                win.hidden_right > 0,
            );
            if wheel_step < 0 && win.hidden_left > 0 {
                let delta = (-wheel_step) as usize;
                next_start = Some(win.start_idx.saturating_sub(delta));
                manual_nav = true;
                ui.ctx().request_repaint();
            } else if wheel_step > 0 && win.hidden_right > 0 {
                let delta = wheel_step as usize;
                next_start = Some(
                    win.start_idx
                        .saturating_add(delta)
                        .min(total.saturating_sub(1)),
                );
                manual_nav = true;
                ui.ctx().request_repaint();
            }

            if let Some(ns) = next_start {
                ui.ctx().data_mut(|d| d.insert_temp(win_id, ns));
            }
            if manual_nav {
                delta_view.follow_live = false;
            }

            // P0-2: Full-width chronological scrubber matching active author hue
            paint_delta_author_scrubber(
                ui,
                view,
                state,
                ledger,
                delta_view,
                filtered_indices,
                selected_idx,
                inner_w,
                p,
                dark,
            );
        });
}

#[allow(clippy::too_many_arguments)]
fn paint_delta_author_scrubber(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    ledger: &FileRevisionLedger,
    delta_view: &mut StageDeltaView,
    filtered_indices: &[usize],
    selected_idx: &mut usize,
    width: f32,
    p: theme::Palette,
    dark: bool,
) {
    let total = filtered_indices.len();
    if total == 0 {
        return;
    }
    let (rect, resp) = ui.allocate_exact_size(vec2(width, DELTA_SCRUBBER_H), Sense::click_and_drag());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    if !rect.is_finite() {
        return;
    }

    let pad_x = 8.0_f32;
    let x0 = rect.left() + pad_x;
    let x1 = (rect.right() - pad_x).max(x0 + 1.0_f32);
    let span = (x1 - x0).max(1.0_f32);
    let cy = rect.center().y;

    if (resp.clicked() || resp.dragged()) && total > 1 {
        if let Some(pos) = resp.interact_pointer_pos() {
            let raw_frac = (pos.x - x0) / span;
            if raw_frac.is_finite() {
                let frac = raw_frac.clamp(0.0_f32, 1.0_f32);
                let target = ((frac * (total - 1) as f32).round() as usize).min(total - 1);
                if target != *selected_idx {
                    *selected_idx = target;
                    if let Some(rev) = ledger.revisions.get(filtered_indices[target]) {
                        delta_view.selected_rev_id = Some(rev.id);
                        state.last_filmstrip_rev_id = None;
                    }
                    delta_view.follow_live = false;
                    delta_view.playing = false;
                }
            }
        }
    }

    let active_hue = filtered_indices
        .get(*selected_idx)
        .and_then(|&idx| ledger.revisions.get(idx))
        .map(|rev| {
            if rev.persona_id.is_empty() {
                p.teal
            } else {
                view.color(&rev.persona_id)
            }
        })
        .unwrap_or(p.teal);
    let active_ink = p.ink_on(active_hue, p.plinth);

    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    let track_h = 3.0_f32;
    let track_rect = Rect::from_min_max(
        pos2(x0, cy - track_h * 0.5_f32),
        pos2(x1, cy + track_h * 0.5_f32),
    );
    painter.rect_filled(
        track_rect,
        CornerRadius::same(2),
        if dark { p.hairline } else { light_ui_stroke(p) },
    );

    let active_frac = if total <= 1 {
        1.0_f32
    } else {
        *selected_idx as f32 / (total - 1) as f32
    };
    let active_x = egui::lerp(x0..=x1, active_frac);
    let fill_rect = Rect::from_min_max(
        pos2(x0, cy - track_h * 0.5_f32),
        pos2(active_x.max(x0 + 3.0_f32), cy + track_h * 0.5_f32),
    );
    painter.rect_filled(
        fill_rect,
        CornerRadius::same(2),
        active_ink.gamma_multiply(if dark { 0.85_f32 } else { 0.88_f32 }),
    );

    // Step tick markers in each step's author hue
    let step_stride = (total / 24).max(1);
    for i in (0..total).step_by(step_stride) {
        if i == *selected_idx {
            continue;
        }
        let frac = if total <= 1 {
            1.0_f32
        } else {
            i as f32 / (total - 1) as f32
        };
        let tx = egui::lerp(x0..=x1, frac);
        let tick_hue = ledger
            .revisions
            .get(filtered_indices[i])
            .map(|r| {
                if r.persona_id.is_empty() {
                    p.teal
                } else {
                    view.color(&r.persona_id)
                }
            })
            .unwrap_or(p.muted);
        painter.circle_filled(
            pos2(tx, cy),
            2.1_f32,
            p.ink_on(tick_hue, p.plinth)
                .gamma_multiply(if dark { 0.62_f32 } else { 0.78_f32 }),
        );
    }

    // Active step medallion handle
    painter.circle_filled(pos2(active_x, cy), 5.6_f32, active_ink.gamma_multiply(0.24_f32));
    painter.circle_filled(pos2(active_x, cy), 3.7_f32, active_ink);
    painter.circle_filled(pos2(active_x, cy), 1.4_f32, p.panel);
}

fn paint_delta_empty_surface(
    ui: &mut Ui,
    delta_view: &mut StageDeltaView,
    surface_w: f32,
    avail_h: f32,
    p: theme::Palette,
    dark: bool,
) {
    let has_filter = delta_view.persona_filter.is_some() || delta_view.file_filter.is_some();
    let inner_w = (surface_w - 32.0_f32).max(160.0_f32);
    egui::Frame::new()
        .fill(p.panel)
        .stroke(Stroke::new(
            1.0_f32,
            if dark { p.border } else { light_ui_stroke(p) },
        ))
        .corner_radius(CornerRadius::same(10))
        .shadow(widgets::folio_shadow(dark))
        .inner_margin(Margin::symmetric(16, 20))
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.set_min_height((avail_h - 42.0_f32).max(120.0_f32));
            let top_pad = (avail_h - 140.0_f32) * 0.35_f32;
            ui.add_space(if top_pad.is_finite() {
                top_pad.clamp(8.0_f32, 96.0_f32)
            } else {
                8.0_f32
            });
            ui.vertical_centered(|ui| {
                design::quiet_section_label(ui, "Changes");
                ui.add_space(4.0_f32);
                ui.label(design::safe_display_serif(
                    if has_filter {
                        "No file revisions match this filter"
                    } else {
                        "No file revisions yet"
                    },
                    21.0_f32,
                    p.text,
                ));
                ui.add_space(4.0_f32);
                ui.label(
                    RichText::new(
                        "As personas write or edit workspace files and assets, live visual before→after diffs appear here.",
                    )
                    .size(12.0_f32)
                    .color(p.muted),
                );
                ui.add_space(12.0_f32);
                let btn_pad_x = ui.spacing().button_padding.x * 2.0_f32 + 2.0_f32;
                let btn_gap = 8.0_f32;
                let back_w = (WidgetText::from("← Stage graph")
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
                let reset_w = if has_filter {
                    (WidgetText::from(design::semibold("Show all changes", 13.5_f32))
                        .into_galley(
                            ui,
                            Some(TextWrapMode::Extend),
                            f32::INFINITY,
                            TextStyle::Button,
                        )
                        .size()
                        .x
                        + btn_pad_x)
                        .ceil()
                } else {
                    0.0_f32
                };
                let row_w = if has_filter {
                    reset_w + btn_gap + back_w
                } else {
                    back_w
                };
                let row_h = ui.spacing().interact_size.y;
                ui.allocate_ui_with_layout(
                    vec2(row_w.min(inner_w), row_h),
                    egui::Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = btn_gap;
                        if has_filter
                            && ui
                                .allocate_ui_with_layout(
                                    vec2(reset_w, row_h),
                                    egui::Layout::centered_and_justified(
                                        egui::Direction::LeftToRight,
                                    ),
                                    |ui| theme::primary_btn(ui, "Show all changes"),
                                )
                                .inner
                                .clicked()
                        {
                            delta_view.persona_filter = None;
                            delta_view.file_filter = None;
                        }
                        if ui
                            .add_sized(
                                [back_w, row_h],
                                egui::Button::new("← Stage graph")
                                    .wrap_mode(TextWrapMode::Extend),
                            )
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .clicked()
                        {
                            delta_view.collapse();
                        }
                    },
                );
            });
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_transition_labels_never_underflow_on_zero_or_min() {
        let zero_asset = RevisionSource::Asset {
            asset_id: "a1".to_owned(),
            revision: 0,
            tool: "asset.create".to_owned(),
        };
        assert_eq!(
            format_revision_transition_labels(&zero_asset, None),
            ("none".to_owned(), "v0".to_owned())
        );

        let min_asset = RevisionSource::Asset {
            asset_id: "a1".to_owned(),
            revision: i64::MIN,
            tool: "asset.create".to_owned(),
        };
        assert_eq!(
            format_revision_transition_labels(&min_asset, None),
            ("none".to_owned(), format!("v{}", i64::MIN))
        );

        let rev1_asset = RevisionSource::Asset {
            asset_id: "a1".to_owned(),
            revision: 1,
            tool: "asset.create".to_owned(),
        };
        assert_eq!(
            format_revision_transition_labels(&rev1_asset, None),
            ("none".to_owned(), "v1".to_owned())
        );

        let rev3_asset = RevisionSource::Asset {
            asset_id: "a1".to_owned(),
            revision: 3,
            tool: "asset.update".to_owned(),
        };
        assert_eq!(
            format_revision_transition_labels(&rev3_asset, None),
            ("v2".to_owned(), "v3".to_owned())
        );
        assert_eq!(
            format_revision_transition_labels(&rev3_asset, Some(1)),
            ("v1".to_owned(), "v3".to_owned())
        );

        let zero_ws = RevisionSource::Workspace {
            tool: "workspace.write".to_owned(),
            path_rev: 0,
            replacements: None,
        };
        assert_eq!(
            format_revision_transition_labels(&zero_ws, None),
            ("none".to_owned(), "#0".to_owned())
        );

        let rev2_ws = RevisionSource::Workspace {
            tool: "workspace.edit".to_owned(),
            path_rev: 2,
            replacements: Some(1),
        };
        assert_eq!(
            format_revision_transition_labels(&rev2_ws, None),
            ("#1".to_owned(), "#2".to_owned())
        );
    }
}
