//! Enhancement B: In-Place Visual Delta Stage, revision helpers, file chips,
//! provenance source strip, filmstrip scrubber, and empty delta surface.
use super::super::super::widgets;
use super::super::{
    clock,
    model::{clip, DeliveryNode, Node, PersonaNow},
    stream::{self, paint_hscroll_overflow_controls, HScrollOverflowSpec, StreamMonitorState},
    Actions, Focus, View,
};
use super::{
    edges::paint_peer_arcs, paint_header_pill, paint_single_column_bay, paint_tracked_col_header,
    persona_card::paint_personas_column, resolve_active_lit_cached, tooltips_allowed,
    DeltaSurfaceCache, LayoutMetrics, StageDeltaView, State, COL_INSET_X, HEADER_GAP,
};
use crate::desktop::{
    delta::{
        service::{DeltaService, Priority},
        ui as delta_ui, ArchiveDeltaData, ChangeKind, DeltaResult, DeltaVisual, FileRevision,
        FileRevisionLedger, RevisionSource,
    },
    design, theme,
};
use eframe::egui::{
    self, pos2, vec2, Align, Color32, CornerRadius, CursorIcon, Margin, Pos2, Rect, RichText,
    Sense, Shape, Stroke, StrokeKind, TextStyle, TextWrapMode, Ui, UiBuilder, WidgetText,
};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

const DELTA_HEADER_H: f32 = 26.0_f32;
const DELTA_FILMSTRIP_H: f32 = 98.0_f32;
const DELTA_STEP_W: f32 = 132.0_f32;
const DELTA_STEP_H: f32 = 84.0_f32;
const DELTA_STEP_GAP: f32 = 8.0_f32;
const DELTA_PLAY_INTERVAL_SECS: f64 = 1.5_f64;
const MAX_DELTA_FILE_CHIPS: usize = 3;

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

fn line_delta_stat(added: usize, removed: usize, p: theme::Palette) -> Option<(String, Color32)> {
    match (added, removed) {
        (0, 0) => None,
        (a, 0) => Some((format!("+{a}"), p.green)),
        (0, r) => Some((format!("−{r}"), p.coral)),
        (a, r) => {
            let tone = if a >= r { p.green } else { p.coral };
            Some((format!("+{a} −{r}"), tone))
        }
    }
}

pub(super) fn revision_compact_stat(
    rev: &FileRevision,
    delta: Option<&DeltaResult>,
    p: theme::Palette,
) -> Option<(String, Color32)> {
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
                if let Some(pct) = img.changed_pct {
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
            DeltaVisual::Kicad(_) | DeltaVisual::SummaryOnly { .. } => {}
        }
        if let Some((txt, col)) = d.chips.first() {
            return Some((txt.clone(), *col));
        }
    }
    if let Some(bd) = rev.byte_delta() {
        if bd > 0 {
            return Some((format!("+{}", compact_bytes(bd.unsigned_abs())), p.green));
        } else if bd < 0 {
            return Some((format!("−{}", compact_bytes(bd.unsigned_abs())), p.coral));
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

fn consider_delivery_revision<'a>(
    best: &mut Option<((bool, u8, bool, i64), &'a FileRevision)>,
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
    let mut best: Option<((bool, u8, bool, i64), &'a FileRevision)> = None;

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

        // Left Rail editorial header (`01 Personas` + optional `All personas` reset pill)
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
        paint_single_column_bay(ui.painter(), col1_rect, rail_header.bottom(), p, dark);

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
                ui_now,
                keyboard_free,
                p,
                dark,
            );
        },
    );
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

    // 1. Collect newest-first revision indices filtered by work scope and persona_filter,
    //    matching `LATEST CHANGES` and `Delta Sequence` ordering and counts consistently.
    let persona_indices: Vec<usize> = match (view.scope_work, delta_view.persona_filter.as_deref()) {
        (None, None) => (0..ledger.revisions.len()).rev().collect(),
        (None, Some(pid)) => ledger
            .by_persona
            .get(pid)
            .map(|idxs| idxs.iter().rev().copied().collect())
            .unwrap_or_default(),
        (Some(wid), Some(pid)) => ledger
            .by_persona
            .get(pid)
            .map(|idxs| {
                idxs.iter()
                    .rev()
                    .copied()
                    .filter(|&idx| ledger.revisions.get(idx).is_some_and(|rev| rev.work_id == wid))
                    .collect()
            })
            .unwrap_or_default(),
        (Some(wid), None) => ledger.work_revision_indices(wid).iter().rev().copied().collect(),
    };

    // 2. Identify top 3 highest-signal file paths before applying file_filter
    let top_files = Arc::new(collect_top_delta_files_indices(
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
    ui_now: f64,
    keyboard_free: bool,
    p: theme::Palette,
    dark: bool,
) {
    let surface_w = delta_rect.width().max(240.0_f32);
    ui.set_width(surface_w);
    ui.spacing_mut().item_spacing.y = 6.0_f32;

    // Drop stale persona filter if persona no longer exists and has no ledger entries (O(1))
    if delta_view.persona_filter.as_deref().is_some_and(|pid| {
        view.model.persona(pid).is_none() && ledger.persona_revision_count(pid) == 0
    }) {
        delta_view.persona_filter = None;
    }

    let (top_files, filtered_indices) =
        ensure_delta_surface_cache(state, view, ledger, delta_view, p, dark);

    let total = filtered_indices.len();
    let mut selected_idx = if total == 0 {
        0
    } else if delta_view.follow_live && !delta_view.playing {
        0
    } else {
        delta_view
            .selected_rev_id
            .and_then(|id| {
                let &rev_idx = ledger.by_id.get(&id)?;
                filtered_indices
                    .binary_search_by(|&i| rev_idx.cmp(&i))
                    .ok()
                    .or_else(|| filtered_indices.iter().position(|&i| i == rev_idx))
            })
            .unwrap_or(0)
    };

    // Keyboard stepping (`←` newer / `→` older) matching visual newest-first filmstrip order
    if keyboard_free && total > 1 {
        if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft))
            && selected_idx > 0
        {
            selected_idx = selected_idx.saturating_sub(1);
            if let Some(rev) = ledger.revisions.get(filtered_indices[selected_idx]) {
                delta_view.selected_rev_id = Some(rev.id);
            }
            delta_view.follow_live = false;
            delta_view.playing = false;
        } else if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight))
            && selected_idx.saturating_add(1) < total
        {
            selected_idx = selected_idx.saturating_add(1);
            if let Some(rev) = ledger.revisions.get(filtered_indices[selected_idx]) {
                delta_view.selected_rev_id = Some(rev.id);
            }
            delta_view.follow_live = false;
            delta_view.playing = false;
        }
    }

    // Auto-play stepping chronologically oldest → newest every 1.5s (stops at newest idx 0 -> 0.0 Hz idle)
    if total <= 1 {
        delta_view.playing = false;
    } else if delta_view.playing {
        if delta_view.last_step_at <= 0.0_f64 || ui_now < delta_view.last_step_at {
            delta_view.last_step_at = ui_now;
        }
        let elapsed = ui_now - delta_view.last_step_at;
        if elapsed >= DELTA_PLAY_INTERVAL_SECS {
            if selected_idx > 0 {
                selected_idx = selected_idx.saturating_sub(1);
                if let Some(rev) = ledger.revisions.get(filtered_indices[selected_idx]) {
                    delta_view.selected_rev_id = Some(rev.id);
                }
                delta_view.last_step_at = ui_now;
            } else {
                delta_view.playing = false;
            }
        }
        if delta_view.playing {
            let rem = (DELTA_PLAY_INTERVAL_SECS - (ui_now - delta_view.last_step_at))
                .clamp(0.05_f64, DELTA_PLAY_INTERVAL_SECS);
            ui.ctx().request_repaint_after(Duration::from_secs_f64(rem));
        }
    }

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
        &top_files,
        &filtered_indices,
        &mut selected_idx,
        surface_w,
        show_left_rail,
        ui_now,
        p,
        dark,
    );

    // Match the left `PERSONAS` rail body top edge (`DELTA_HEADER_H + HEADER_GAP`).
    let header_extra_gap = (HEADER_GAP - ui.spacing().item_spacing.y).max(0.0_f32);
    if header_extra_gap > 0.0_f32 {
        ui.add_space(header_extra_gap);
    }

    if total == 0 {
        let empty_h = (delta_rect.bottom() - ui.cursor().min.y).max(180.0_f32);
        paint_delta_empty_surface(ui, delta_view, surface_w, empty_h, p, dark);
        return;
    }

    // Zone 2: Chronological Visual Filmstrip (`98px` tall `ScrollArea::horizontal`)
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

    // Zone 3: Full Interactive Visual Diff Canvas (fills all remaining height, ~460–540px+)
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

    let folio_resp = egui::Frame::new()
        .fill(p.panel)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(CornerRadius::same(10))
        .shadow(widgets::folio_shadow(dark))
        .inner_margin(inner_margin)
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.set_min_height(inner_h);
            ui.spacing_mut().item_spacing.y = 4.0_f32;
            let prov_h = 18.0_f32;
            paint_delta_revision_source_strip(ui, view, selected_rev, inner_w, prov_h, p, dark);
            let inspector_h = (inner_h - prov_h - 4.0_f32).max(120.0_f32);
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
        });
    design::specimen_card_chrome(ui.painter(), folio_resp.response.rect, 10.0_f32, None, p, dark);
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
                        // Quiet borderless source tag (`WORKSPACE` / `ASSET`) — duplicate `rev_badge`
                        // removed because `paint_delta_inspector` renders it in its header.
                        let src_fill = widgets::dual_wash(p, dark, source_tone);
                        let src_ink = p.ink_on(source_tone, src_fill);
                        let src_g = WidgetText::from(
                            design::mono_bold(source_label, 9.8_f32)
                                .extra_letter_spacing(0.4_f32)
                                .color(src_ink),
                        )
                        .into_galley(ui, Some(TextWrapMode::Extend), f32::INFINITY, TextStyle::Small);
                        let ssz = src_g.size();
                        let (src_rect, src_resp) = ui.allocate_exact_size(
                            vec2(ssz.x.ceil() + 10.0_f32, (ssz.y.ceil() + 3.0_f32).clamp(15.0_f32, height)),
                            Sense::hover(),
                        );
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

fn collect_top_delta_files_indices(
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
        (b.1 > 1)
            .cmp(&(a.1 > 1))
            .then_with(|| a.2.cmp(&b.2))
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.3.cmp(&a.3))
            .then_with(|| a.0.cmp(b.0))
    });

    let mut chosen: Vec<(&str, usize, &FileRevision)> = Vec::with_capacity(MAX_DELTA_FILE_CHIPS);
    let mut seen_ranks = [false; 5];
    for &(path, cnt, rank, _, rev) in &ranked {
        if chosen.len() >= MAX_DELTA_FILE_CHIPS {
            break;
        }
        if cnt > 1 && (rank as usize) < seen_ranks.len() && !seen_ranks[rank as usize] {
            seen_ranks[rank as usize] = true;
            chosen.push((path, cnt, rev));
        }
    }
    for &(path, cnt, _, _, rev) in &ranked {
        if chosen.len() >= MAX_DELTA_FILE_CHIPS {
            break;
        }
        if !chosen.iter().any(|(p_existing, _, _)| *p_existing == path) {
            chosen.push((path, cnt, rev));
        }
    }

    if let Some(active) = active_filter {
        if !chosen.iter().any(|(path, _, _)| *path == active) {
            if let Some(&(path, cnt, _, _, rev)) =
                ranked.iter().find(|(path, _, _, _, _)| *path == active)
            {
                if chosen.len() >= MAX_DELTA_FILE_CHIPS {
                    chosen.pop();
                }
                chosen.push((path, cnt, rev));
            }
        }
    }

    chosen
        .into_iter()
        .map(|(path, count, rev)| DeltaFileChipInfo {
            full_path: path.to_owned(),
            short_name: rev.short_name().to_owned(),
            count,
            tone: revision_format_tone(rev, p),
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn paint_delta_micro_header(
    ui: &mut Ui,
    view: &View,
    ledger: &FileRevisionLedger,
    delta_view: &mut StageDeltaView,
    top_files: &[DeltaFileChipInfo],
    filtered_indices: &[usize],
    selected_idx: &mut usize,
    surface_w: f32,
    show_left_rail: bool,
    ui_now: f64,
    p: theme::Palette,
    dark: bool,
) {
    let total = filtered_indices.len();
    let compact_controls = surface_w < 540.0_f32;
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
    let cur_file_filter = delta_view.file_filter.clone();
    let mut clear_persona_filter = false;
    let mut next_file_filter: Option<Option<String>> = None;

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
                let title_budget_solo = (left_avail - clear_reserve).max(64.0_f32);
                let chip_reserve = if top_files.len() > 1 && left_avail >= 360.0_f32 {
                    124.0_f32
                } else {
                    0.0_f32
                };
                let title_target_w = if chip_reserve > 0.0_f32 {
                    (title_budget_solo - chip_reserve)
                        .max(220.0_f32)
                        .min(title_budget_solo)
                } else {
                    title_budget_solo
                };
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
                        (g.size().x <= title_target_w).then_some(g)
                    })
                    .or_else(|| {
                        candidates.iter().find_map(|cand| {
                            let g = shape_title(ui, cand);
                            (g.size().x <= title_budget_solo).then_some(g)
                        })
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
                            title_budget_solo,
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

                if show_inline_persona_clear && ui.available_width() >= 22.0_f32 {
                    if paint_delta_chip_btn(
                        ui,
                        "×",
                        "Clear persona filter and show all personas",
                        p.accent,
                        true,
                        true,
                        allow_tooltips,
                        p,
                        dark,
                    ) {
                        clear_persona_filter = true;
                    }
                }

                // Compact file-path filter chips (All + up to 3 high-signal files) when room permits
                if top_files.len() > 1 && ui.available_width() >= 90.0_f32 {
                    let all_sel = cur_file_filter.is_none();
                    if paint_delta_chip_btn(
                        ui,
                        "All",
                        "Show changes across all files",
                        p.teal,
                        all_sel,
                        true,
                        allow_tooltips,
                        p,
                        dark,
                    ) {
                        next_file_filter = Some(None);
                    }
                    for f in top_files {
                        let is_sel =
                            cur_file_filter.as_deref() == Some(f.full_path.as_str());
                        let avail = ui.available_width();
                        let label = stream::elide_filename_middle_chars(&f.short_name, 18);
                        let (galley, est_w) = shape_delta_chip(ui, &label);
                        let galley = if est_w <= avail {
                            galley
                        } else if !is_sel {
                            continue;
                        } else if avail < 42.0_f32 {
                            break;
                        } else {
                            let text_cap = (avail - DELTA_CHIP_PAD_X).max(16.0_f32);
                            let fitted = theme::elide_filename_to_width(
                                ui,
                                &f.short_name,
                                text_cap,
                                |s| design::mono_bold(s, 10.0_f32),
                            );
                            let (g, fitted_w) = shape_delta_chip(ui, fitted.as_ref());
                            if fitted_w > avail + 0.5_f32 {
                                break;
                            }
                            g
                        };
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
                            if is_sel {
                                next_file_filter = Some(None);
                            } else {
                                next_file_filter = Some(Some(f.full_path.clone()));
                            }
                        }
                    }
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

                // `[● Live]` / `[○ Live]` toggle with crisp vector status indicator
                if paint_delta_icon_chip_btn(
                    ui,
                    DeltaChipIcon::LiveDot {
                        live: delta_view.follow_live,
                    },
                    Some("Live"),
                    if delta_view.follow_live {
                        "Following newest file changes live (click to lock step)"
                    } else {
                        "Jump to newest change and follow live updates"
                    },
                    p.teal,
                    delta_view.follow_live,
                    true,
                    allow_tooltips,
                    p,
                    dark,
                ) {
                    delta_view.follow_live = !delta_view.follow_live;
                    if delta_view.follow_live {
                        delta_view.playing = false;
                        if total > 0 {
                            *selected_idx = 0;
                            if let Some(rev) = ledger.revisions.get(filtered_indices[0]) {
                                delta_view.selected_rev_id = Some(rev.id);
                            }
                        }
                    }
                }

                // `[▶ Play]` / `[|| Pause]`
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
                    if delta_view.playing {
                        "Pause visual diff playback"
                    } else {
                        "Auto-advance chronological diffs every 1.5s"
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
                        if *selected_idx == 0 {
                            *selected_idx = total.saturating_sub(1);
                            if let Some(rev) = ledger.revisions.get(filtered_indices[*selected_idx])
                            {
                                delta_view.selected_rev_id = Some(rev.id);
                            }
                        }
                    }
                }

                ui.add_space(2.0_f32);

                // `[▶]` step right (older revision)
                let can_older = total > 0 && selected_idx.saturating_add(1) < total;
                if paint_delta_icon_chip_btn(
                    ui,
                    DeltaChipIcon::StepNext,
                    None,
                    "Older revision (→)",
                    p.muted,
                    false,
                    can_older,
                    allow_tooltips,
                    p,
                    dark,
                ) && can_older
                {
                    *selected_idx = selected_idx.saturating_add(1);
                    if let Some(rev) = ledger.revisions.get(filtered_indices[*selected_idx]) {
                        delta_view.selected_rev_id = Some(rev.id);
                    }
                    delta_view.follow_live = false;
                    delta_view.playing = false;
                }

                // `Step K/N` readout (chronological step number; newest = N/N)
                let step_txt = if total == 0 {
                    "Step 0/0".to_owned()
                } else {
                    let chrono_step = total.saturating_sub(*selected_idx);
                    format!("Step {chrono_step}/{total}")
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

                // `[◀]` step left (newer revision)
                let can_newer = total > 0 && *selected_idx > 0;
                if paint_delta_icon_chip_btn(
                    ui,
                    DeltaChipIcon::StepPrev,
                    None,
                    "Newer revision (←)",
                    p.muted,
                    false,
                    can_newer,
                    allow_tooltips,
                    p,
                    dark,
                ) && can_newer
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
    } else if let Some(new_filter) = next_file_filter {
        delta_view.file_filter = new_filter;
        delta_view.playing = false;
    }
}

const DELTA_CHIP_PAD_X: f32 = 14.0_f32;
const DELTA_CHIP_ICON_W: f32 = 8.0_f32;
const DELTA_CHIP_ICON_GAP: f32 = 4.5_f32;

#[derive(Clone, Copy)]
enum DeltaChipIcon {
    LiveDot { live: bool },
    Play,
    Pause,
    StepPrev,
    StepNext,
    BackArrow,
}

fn paint_delta_chip_icon(painter: &egui::Painter, center: Pos2, icon: DeltaChipIcon, ink: Color32) {
    match icon {
        DeltaChipIcon::LiveDot { live } => {
            if live {
                painter.circle_filled(center, 4.4_f32, ink.gamma_multiply(0.22_f32));
                painter.circle_filled(center, 2.7_f32, ink);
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
    paint_delta_chip_btn_impl(ui, None, Some(galley), || tip, tone, active, enabled, allow_tooltips, p, dark)
}

#[allow(clippy::too_many_arguments)]
fn paint_delta_icon_chip_btn(
    ui: &mut Ui,
    icon: DeltaChipIcon,
    label: Option<&str>,
    tip: &str,
    tone: Color32,
    active: bool,
    enabled: bool,
    allow_tooltips: bool,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let galley = label.map(|txt| shape_delta_chip(ui, txt).0);
    paint_delta_chip_btn_impl(ui, Some(icon), galley, || tip, tone, active, enabled, allow_tooltips, p, dark)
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
    paint_delta_chip_btn_impl(ui, None, Some(galley), tip_fn, tone, active, enabled, allow_tooltips, p, dark)
}

#[allow(clippy::too_many_arguments)]
fn paint_delta_chip_btn_impl<T: Into<WidgetText>>(
    ui: &mut Ui,
    icon: Option<DeltaChipIcon>,
    galley: Option<Arc<egui::Galley>>,
    tip_fn: impl FnOnce() -> T,
    tone: Color32,
    active: bool,
    enabled: bool,
    allow_tooltips: bool,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let (desired_w, desired_h) = match (icon, galley.as_ref()) {
        (Some(_), Some(g)) => {
            let sz = g.size();
            let w = (7.5_f32 + DELTA_CHIP_ICON_W + DELTA_CHIP_ICON_GAP + sz.x + 8.0_f32).ceil();
            let h = (sz.y.ceil() + 7.0_f32).clamp(20.0_f32, DELTA_HEADER_H);
            (w, h)
        }
        (Some(_), None) => (22.0_f32, 20.0_f32),
        (None, Some(g)) => {
            let sz = g.size();
            let w = (sz.x.ceil() + DELTA_CHIP_PAD_X).max(22.0_f32);
            let h = (sz.y.ceil() + 7.0_f32).clamp(20.0_f32, DELTA_HEADER_H);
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
        p.muted.gamma_multiply(if dark { 0.62_f32 } else { 0.68_f32 })
    } else if active {
        p.ink_on(tone, fill)
    } else if tone == p.muted {
        if hovered { p.text } else { p.muted }
    } else {
        p.ink_on(tone, fill)
    };
    let stroke_col = if !enabled {
        p.border.gamma_multiply(if dark { 0.55_f32 } else { 0.72_f32 })
    } else if active {
        ink.gamma_multiply(if dark { 0.72_f32 } else { 0.62_f32 })
    } else if hovered {
        p.border.lerp_to_gamma(ink, 0.48_f32)
    } else {
        p.border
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
            let icon_center = pos2(
                rect.left() + 7.5_f32 + DELTA_CHIP_ICON_W * 0.5_f32,
                rect.center().y,
            );
            paint_delta_chip_icon(painter, icon_center, ic, ink);
            let text_x = rect.left() + 7.5_f32 + DELTA_CHIP_ICON_W + DELTA_CHIP_ICON_GAP;
            painter.galley(pos2(text_x, rect.center().y - sz.y * 0.5_f32), g, ink);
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
    let inner_w =
        (surface_w - f32::from(frame_margin.left + frame_margin.right) - 2.0_f32).max(160.0_f32);
    let scroll_h =
        (DELTA_FILMSTRIP_H - f32::from(frame_margin.top + frame_margin.bottom) - 2.0_f32)
            .max(DELTA_STEP_H);

    // Recessed filmstrip tray with crisp `0.85px p.hairline` architectural border
    egui::Frame::new()
        .fill(p.plinth)
        .stroke(Stroke::new(0.85_f32, p.hairline))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(frame_margin)
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.set_min_height(scroll_h);
            ui.set_max_height(scroll_h);

            let edge_pad_x = 4.0_f32;
            let stride = DELTA_STEP_W + DELTA_STEP_GAP;
            let total_w = if total == 0 {
                1.0_f32
            } else {
                edge_pad_x * 2.0_f32
                    + (total as f32) * DELTA_STEP_W
                    + (total.saturating_sub(1) as f32) * DELTA_STEP_GAP
            };

            let nudge_id = egui::Id::new((
                "stage-delta-filmstrip-nudge",
                delta_view.persona_filter.as_deref(),
                delta_view.file_filter.as_deref(),
            ));
            let mut film_scroll = egui::ScrollArea::horizontal()
                .id_salt((
                    "stage-delta-filmstrip",
                    delta_view.persona_filter.as_deref(),
                    delta_view.file_filter.as_deref(),
                ))
                .max_height(scroll_h)
                .min_scrolled_height(scroll_h)
                .auto_shrink([false, false]);
            if let Some(off) = ui.ctx().data_mut(|d| d.remove_temp::<f32>(nudge_id)) {
                film_scroll = film_scroll.horizontal_scroll_offset(off);
            }

            let scroll_out = film_scroll.show_viewport(ui, |ui, viewport| {
                    let (content_rect, _) =
                        ui.allocate_exact_size(vec2(total_w, DELTA_STEP_H), Sense::hover());

                    // Auto-scroll to active card ONLY on initial open or selection change (0.0 Hz idle)
                    let active_rev_id = filtered_indices
                        .get(*selected_idx)
                        .and_then(|&idx| ledger.revisions.get(idx))
                        .map(|r| r.id);
                    let selection_changed = !state.last_filmstrip_expanded
                        || state.last_filmstrip_rev_id != active_rev_id;
                    if selection_changed {
                        state.last_filmstrip_expanded = true;
                        state.last_filmstrip_rev_id = active_rev_id;
                        if total > 0 {
                            let sel_x =
                                content_rect.left() + edge_pad_x + (*selected_idx as f32) * stride;
                            let sel_rect = Rect::from_min_size(
                                pos2(sel_x, content_rect.top()),
                                vec2(DELTA_STEP_W, DELTA_STEP_H),
                            );
                            let align = if delta_view.follow_live {
                                Some(Align::Min)
                            } else {
                                None
                            };
                            ui.scroll_to_rect(
                                sel_rect.expand2(vec2(edge_pad_x, 0.0_f32)),
                                align,
                            );
                        }
                    }

                    let vis_start =
                        (((viewport.min.x - edge_pad_x) / stride).floor().max(0.0_f32) as usize)
                            .saturating_sub(1)
                            .min(total);
                    let vis_end =
                        ((((viewport.max.x - edge_pad_x) / stride).ceil().max(0.0_f32) as usize)
                            .saturating_add(2))
                        .max(vis_start)
                        .min(total);

                    for i in vis_start..vis_end {
                        let Some(rev) = ledger.revisions.get(filtered_indices[i]) else {
                            continue;
                        };
                        let chrono_step = total.saturating_sub(i);
                        let card_x = content_rect.left() + edge_pad_x + (i as f32) * stride;
                        let card_rect = Rect::from_min_size(
                            pos2(card_x, content_rect.top()),
                            vec2(DELTA_STEP_W, DELTA_STEP_H),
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
                            p.border.lerp_to_gamma(p.ink_on(person_col, card_fill), 0.5_f32)
                        } else {
                            p.border
                        };

                        let painter = ui.painter().with_clip_rect(card_rect.intersect(ui.clip_rect()));
                        painter.rect_filled(card_rect, CornerRadius::same(7), card_fill);
                        painter.rect_stroke(
                            card_rect,
                            CornerRadius::same(7),
                            Stroke::new(if is_selected { 1.45_f32 } else { 0.85_f32 }, card_border),
                            StrokeKind::Inside,
                        );

                        // Row 1 (top 20px): `#k · rev_badge` | time
                        let row1_cy = card_rect.top() + 10.0_f32;
                        let time_txt = clock(rev.created);
                        let time_g = WidgetText::from(
                            RichText::new(&time_txt)
                                .monospace()
                                .size(10.0_f32)
                                .color(p.muted),
                        )
                        .into_galley(
                            ui,
                            Some(TextWrapMode::Extend),
                            f32::INFINITY,
                            TextStyle::Small,
                        );
                        let time_w = time_g.size().x;
                        let time_h = time_g.size().y;
                        let left_max = (DELTA_STEP_W - 12.0_f32 - time_w - 4.0_f32).max(28.0_f32);
                        let step_hdr = format!("#{chrono_step} · {}", rev.rev_badge());
                        let step_col = if is_selected {
                            p.ink_on(person_col, card_fill)
                        } else {
                            p.muted
                        };
                        let hdr_g = WidgetText::from(
                            design::mono_bold(&step_hdr, 10.0_f32).color(step_col),
                        )
                        .into_galley(
                            ui,
                            Some(TextWrapMode::Truncate),
                            left_max,
                            TextStyle::Small,
                        );
                        let hdr_h = hdr_g.size().y;
                        painter.galley(
                            pos2(card_rect.left() + 6.0_f32, row1_cy - hdr_h * 0.5_f32),
                            hdr_g,
                            step_col,
                        );
                        painter.galley(
                            pos2(
                                card_rect.right() - 6.0_f32 - time_w,
                                row1_cy - time_h * 0.5_f32,
                            ),
                            time_g,
                            p.muted,
                        );

                        // Row 2 (middle 120×44px): mini visual delta thumbnail
                        let thumb_rect = Rect::from_min_size(
                            pos2(card_rect.left() + 6.0_f32, card_rect.top() + 20.0_f32),
                            vec2(120.0_f32, 44.0_f32),
                        );
                        let delta =
                            delta_service.get_or_request(rev.delta_key(), Priority::Visible);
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

                        // Row 3 (bottom 20px): persona dot + full readable truncated filename
                        let row3_cy = card_rect.bottom() - 10.0_f32;
                        let dot_col = p.ink_on(person_col, card_fill);
                        painter.circle_filled(
                            pos2(card_rect.left() + 8.5_f32, row3_cy),
                            2.3_f32,
                            dot_col,
                        );
                        let name_x = card_rect.left() + 14.0_f32;
                        let name_max_w = (card_rect.right() - 6.0_f32 - name_x).max(24.0_f32);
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
                });
            paint_hscroll_overflow_controls(
                ui,
                HScrollOverflowSpec {
                    viewport: scroll_out.inner_rect,
                    offset_x: scroll_out.state.offset.x,
                    content_w: scroll_out.content_size.x,
                    item_count: total,
                    card_w: DELTA_STEP_W,
                    gap: DELTA_STEP_GAP,
                    edge_pad_x,
                    nudge_id,
                    tone: p.teal,
                    bg: p.plinth,
                    top_lane_h: None,
                },
                p,
                dark,
            );
        });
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
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(CornerRadius::same(10))
        .shadow(widgets::folio_shadow(dark))
        .inner_margin(Margin::symmetric(16, 20))
        .show(ui, |ui| {
            ui.set_width(inner_w);
            ui.set_min_height((avail_h - 42.0_f32).max(120.0_f32));
            ui.add_space(((avail_h - 140.0_f32) * 0.35_f32).clamp(8.0_f32, 96.0_f32));
            ui.vertical_centered(|ui| {
                design::quiet_section_label(ui, "Changes");
                ui.add_space(4.0_f32);
                ui.label(design::safe_display(
                    if has_filter {
                        "No file revisions match this filter"
                    } else {
                        "No file revisions yet"
                    },
                    20.0_f32,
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
