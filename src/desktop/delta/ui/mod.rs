//! In-place visual delta UI components for Persona Studio.
//!
//! Provides three theme-aware, zero-popup visual instruments calibrated for both
//! Graphite Dark and Paper Light:
//! 1. [`paint_delta_mini_thumb`] — crisp miniature visual delta preview from `38×24px`
//!    Stage persona cards up to `220×110px` Live Dock cards.
//! 2. [`paint_delta_card`] — clickable change specimen card for Live Dock & Focus Drawer.
//! 3. [`paint_delta_inspector`] — full interactive in-place before→after diff viewer
//!    for both compact (`326px`) Focus Drawers and wide (`720px+`) Expanded Stage Canvases.

mod archive;
mod document;
mod hunks;
mod image;
mod kicad;
mod metrics;
mod primitives;
mod thumbs;

pub use thumbs::paint_delta_mini_thumb;

/// Returns `true` when `delta` carries genuine visual media (raster/SVG image,
/// KiCad vector diff, or an embedded raster preview such as PDF page 1).
#[inline]
pub fn is_visual_delta(delta: Option<&DeltaResult>) -> bool {
    delta.is_some_and(DeltaResult::is_visual)
}

use super::{
    service::{BlobFetchState, DeltaService},
    DefaultInspectMode, DeltaKey, DeltaResult, DeltaVisual, FileRevision, PreviewBytes,
    PreviewPayload, PreviewSide, SectionChangeKind, SectionChangeMarker,
};
use archive::{
    paint_archive_inspector_body, paint_code_inspector_body, paint_loading_body,
    paint_summary_only_body,
};
use crate::desktop::{
    design,
    renderers::{
        kicad::diff::KicadDiffViewState,
        probe_bytes,
        shell::{ShellChrome, ViewerShell},
        FormatPresentation, RenderInput, RenderProfile, SectionMarkerTone, ShellAction,
    },
    theme,
};
use document::paint_document_inspector_body;
use eframe::egui::{
    self, pos2, vec2, Align, Color32, CornerRadius, CursorIcon, FontId, Margin, Rect, RichText,
    Sense, Stroke, StrokeKind, TextStyle, TextWrapMode, Ui, Vec2, WidgetText,
};
use image::{
    image_has_both_revisions, paint_image_inspector_body, ImageBackingKind, IMAGE_MIN_ZOOM,
};
use kicad::paint_kicad_inspector_body;
use metrics::paint_metrics_inspector_body;
use primitives::{
    card_headline, card_key_chip, format_byte_delta, format_byte_size, format_presentation_for,
    format_timestamp, measure_micro_pill_w, paint_bounded_label, paint_compact_filter_input,
    paint_micro_inline_pill,
};
use std::sync::Arc;
use thumbs::{paint_delta_mini_thumb_opts, paint_monogram_mini_thumb};

const PREVIEW_MAX_BYTES: u64 = 24 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Public Inspector Modes, Chrome & State
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InspectMode {
    Preview,
    Diff,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DeltaChromeMode {
    #[default]
    Full,
    CompactEmbedded,
    Headerless,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ImageDiffMode {
    SideBySide,
    #[default]
    Wipe,
    Onion,
    Heatmap,
}

struct PreviewSlot {
    key: DeltaKey,
    side: PreviewSide,
    shell: ViewerShell,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FilterCacheKind {
    Kicad,
    Metrics,
    Code,
    Document,
    Archive,
}

#[derive(Clone, Copy)]
enum ArchiveVirtualRow {
    SectionHeader { group: u8, count: usize },
    Entry { group: u8, idx: usize },
    UnchangedFooter { count: usize },
}

#[derive(Clone, Copy)]
enum HunkVirtualRow {
    Line(usize),
    Gap { skipped: u32 },
}

#[derive(Default)]
struct FilteredListCache {
    key: Option<(u64, FilterCacheKind, usize, String)>,
    indices: Vec<usize>,
    archive_rows: Vec<ArchiveVirtualRow>,
    hunk_rows: Vec<HunkVirtualRow>,
    /// Widest filtered diff line in monospace cells (wide glyphs count as two),
    /// used to size the horizontally scrollable hunk viewer.
    max_line_cells: usize,
}

impl FilteredListCache {
    fn clear(&mut self) {
        self.key = None;
        self.indices.clear();
        self.archive_rows.clear();
        self.hunk_rows.clear();
        self.max_line_cells = 0;
    }

    fn matches(&self, rev_id: u64, kind: FilterCacheKind, source_len: usize, query: &str) -> bool {
        self.key.as_ref().is_some_and(|(r, k, len, q)| {
            *r == rev_id && *k == kind && *len == source_len && q.as_str() == query
        })
    }
}

pub struct DeltaInspectorState {
    pub kicad: KicadDiffViewState,
    pub image_mode: ImageDiffMode,
    pub wipe_pos: f32,
    pub filter: String,
    pub inspect_mode: Option<InspectMode>,
    pub preview_side: PreviewSide,
    onion_alpha: f32,
    image_zoom: f32,
    image_pan: Vec2,
    wipe_dragging: bool,
    prev_image_hud_rect: Option<Rect>,
    prev_image_hud_key: Option<(ImageDiffMode, bool)>,
    single_image_backing: Option<(u64, bool, ImageBackingKind)>,
    last_rev_id: Option<u64>,
    filter_cache: FilteredListCache,
    preview_slots: [Option<PreviewSlot>; 2],
    pending_section_scroll: Option<(DeltaKey, usize)>,
}

impl Default for DeltaInspectorState {
    fn default() -> Self {
        Self {
            kicad: KicadDiffViewState::default(),
            image_mode: ImageDiffMode::default(),
            wipe_pos: 0.5_f32,
            filter: String::new(),
            inspect_mode: None,
            preview_side: PreviewSide::After,
            onion_alpha: 0.5_f32,
            image_zoom: 1.0_f32,
            image_pan: Vec2::ZERO,
            wipe_dragging: false,
            prev_image_hud_rect: None,
            prev_image_hud_key: None,
            single_image_backing: None,
            last_rev_id: None,
            filter_cache: FilteredListCache::default(),
            preview_slots: [None, None],
            pending_section_scroll: None,
        }
    }
}

/// Paper Light structural stroke (`>= 3.3:1` non-text contrast on `p.plinth`, `p.field`, and `p.panel`).
#[inline]
fn light_plinth_border(p: theme::Palette) -> Color32 {
    p.border.lerp_to_gamma(p.muted, 0.65_f32)
}

// ---------------------------------------------------------------------------
// Component 2: Clickable Change Specimen Card (Live Dock & Focus Drawer)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn paint_delta_card(
    ui: &mut Ui,
    rev: &FileRevision,
    delta: Option<&DeltaResult>,
    service: &mut DeltaService,
    persona_name: &str,
    persona_color: Color32,
    selected: bool,
    card_w: f32,
    card_h: f32,
    p: theme::Palette,
    dark: bool,
) -> egui::Response {
    let w = if card_w.is_finite() {
        card_w.max(160.0_f32)
    } else {
        160.0_f32
    };
    let h = if card_h.is_finite() {
        card_h.max(112.0_f32)
    } else {
        112.0_f32
    };
    let (alloc_id, slot_rect) = ui.allocate_space(vec2(w, h));
    if !ui.is_rect_visible(slot_rect) {
        return ui.interact(slot_rect, alloc_id, Sense::hover());
    }

    let corner = CornerRadius::same(9);
    let margin = Margin::symmetric(9, 7);
    let inner_w = (w - f32::from(margin.left + margin.right)).max(120.0_f32);
    let inner_h = (h - f32::from(margin.top + margin.bottom)).max(92.0_f32);
    let gap_y = 4.0_f32;
    let row1_h = 20.0_f32;
    let row3_h = 18.0_f32;
    let row4_h = 16.0_f32;
    let fixed_h = row1_h + row3_h + row4_h + gap_y * 3.0_f32;
    let thumb_h = (inner_h - fixed_h).clamp(32.0_f32, 96.0_f32);

    let hovered = ui.is_enabled() && ui.rect_contains_pointer(slot_rect);

    let fill = if selected {
        p.panel
            .lerp_to_gamma(persona_color, if dark { 0.12_f32 } else { 0.065_f32 })
    } else if hovered {
        p.panel
            .lerp_to_gamma(p.hover, if dark { 0.45_f32 } else { 0.55_f32 })
    } else {
        p.panel
    };
    let border_col = if selected {
        p.ink_on(persona_color, fill)
    } else if hovered {
        p.border_for(persona_color)
    } else if dark {
        p.border
    } else {
        p.border_for(p.muted)
    };
    let stroke_w = if selected { 1.35_f32 } else { 0.9_f32 };

    let fmt_pres = format_presentation_for(rev, delta);
    let fmt_tag = fmt_pres.tag;
    let fmt_tone = fmt_pres.color;
    let rev_badge = rev.rev_badge();
    let ts_label = format_timestamp(rev.created);
    let headline = card_headline(rev, delta);
    let key_chip = card_key_chip(rev, delta, p);

    // Explicitly switch from any parent horizontal gallery layout to top-down
    // inside the pre-allocated card slot BEFORE `egui::Frame::show`.
    let outer = ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(slot_rect)
            .layout(egui::Layout::top_down(Align::Min)),
        |ui| {
            ui.set_width(w);
            ui.set_min_height(h);
            ui.set_max_height(h);

            egui::Frame::new()
                .fill(fill)
                .stroke(Stroke::new(stroke_w, border_col))
                .corner_radius(corner)
                .shadow(p.shadow())
                .inner_margin(margin)
                .show(ui, |ui| {
                    ui.set_width(inner_w);
                    ui.set_min_height(inner_h);
                    ui.set_max_height(inner_h);
                    ui.spacing_mut().item_spacing.y = gap_y;

                    // Row 1 (20px): Persona dot + name + format pill + rev_badge | timestamp
                    egui::Sides::new()
                        .height(row1_h)
                        .spacing(6.0_f32)
                        .shrink_left()
                        .show(
                            ui,
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 3.5_f32;
                                let (dot_r, _) =
                                    ui.allocate_exact_size(vec2(8.0_f32, 8.0_f32), Sense::hover());
                                let dot_ink = p.ink_on(persona_color, fill);
                                ui.painter().circle_filled(
                                    dot_r.center(),
                                    4.0_f32,
                                    dot_ink.gamma_multiply(0.24_f32),
                                );
                                ui.painter().circle_filled(dot_r.center(), 2.3_f32, dot_ink);

                                let name_disp = if persona_name.trim().is_empty() {
                                    rev.persona_id.as_str()
                                } else {
                                    persona_name
                                };
                                let (src_label, src_tone) = match &rev.source {
                                    super::RevisionSource::Workspace { .. } => ("Shared", p.blue),
                                    super::RevisionSource::Asset { .. } => ("Asset", p.amber),
                                };
                                let name_natural_w =
                                    egui::WidgetText::from(design::medium(name_disp, 11.0_f32))
                                        .into_galley(
                                            ui,
                                            Some(egui::TextWrapMode::Extend),
                                            f32::INFINITY,
                                            egui::FontSelection::Default,
                                        )
                                        .size()
                                        .x
                                        .ceil();
                                let min_name_w = if name_natural_w.is_finite() {
                                    name_natural_w.clamp(16.0_f32, 32.0_f32)
                                } else {
                                    16.0_f32
                                };
                                let base_pills_reserve = measure_micro_pill_w(ui, fmt_tag, true)
                                    + measure_micro_pill_w(ui, &rev_badge, true)
                                    + 7.0_f32;
                                let src_pill_w = measure_micro_pill_w(ui, src_label, true) + 3.5_f32;
                                let show_src_pill = ui.available_width()
                                    >= base_pills_reserve + src_pill_w + min_name_w;
                                let pills_reserve = base_pills_reserve
                                    + if show_src_pill { src_pill_w } else { 0.0_f32 };
                                let name_cap = (ui.available_width() - pills_reserve).max(16.0_f32);
                                paint_bounded_label(
                                    ui,
                                    design::medium(name_disp, 11.0_f32).color(p.text),
                                    name_cap,
                                    row1_h,
                                );

                                paint_micro_inline_pill(ui, fmt_tag, fmt_tone, true, p);
                                paint_micro_inline_pill(ui, &rev_badge, p.muted, true, p);
                                if show_src_pill {
                                    paint_micro_inline_pill(ui, src_label, src_tone, true, p);
                                }
                            },
                            |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&ts_label)
                                            .monospace()
                                            .size(9.5_f32)
                                            .color(p.muted),
                                    )
                                    .extend()
                                    .selectable(false),
                                );
                            },
                        );

                    // Row 2 (flex visual preview): crisp miniature delta thumbnail
                    // Suppress duplicate corner stat overlay here because Row 3 renders the single
                    // authoritative key change chip right below the thumbnail.
                    let (thumb_rect, _) =
                        ui.allocate_exact_size(vec2(inner_w, thumb_h), Sense::hover());
                    paint_delta_mini_thumb_opts(
                        ui,
                        thumb_rect,
                        rev,
                        delta,
                        service,
                        persona_color,
                        p,
                        dark,
                        false,
                    );

                    // Row 3 (18px): Filename bold truncated | key change chip
                    egui::Sides::new()
                        .height(row3_h)
                        .spacing(6.0_f32)
                        .shrink_left()
                        .show(
                            ui,
                            |ui| {
                                let name_cap = ui.available_width();
                                theme::filename_label(ui, rev.short_name(), name_cap, |s| {
                                    design::semibold(s, 12.2_f32).color(p.text)
                                });
                            },
                            |ui| {
                                if let Some((ref chip_txt, chip_col)) = key_chip {
                                    paint_micro_inline_pill(ui, chip_txt, chip_col, true, p);
                                }
                            },
                        );

                    // Row 4 (16px): Plain-English delta headline truncated cleanly
                    ui.allocate_ui_with_layout(
                        vec2(inner_w, row4_h),
                        egui::Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.set_width(inner_w);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&headline)
                                        .size(11.0_f32)
                                        .color(p.muted),
                                )
                                .truncate()
                                .selectable(false),
                            );
                        },
                    );
                })
        },
    );

    let card_rect = outer.inner.response.rect;
    design::specimen_card_chrome(
        ui.painter(),
        card_rect,
        9.0_f32,
        selected.then_some(persona_color),
        p,
        dark,
    );

    let card_id = ui.id().with(("delta-card", rev.id, &rev.current.blob_digest));
    let mut resp = ui
        .interact(card_rect, card_id, Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);

    resp = resp.on_hover_ui(|ui| {
        let mut tip = format!("{} ({})", rev.current.path, rev_badge);
        let who = if persona_name.trim().is_empty() {
            rev.persona_id.as_str()
        } else {
            persona_name
        };
        if !who.is_empty() {
            tip.push_str(&format!("\nBy {who} · {ts_label}"));
        }
        if !headline.is_empty() {
            tip.push_str(&format!("\n{headline}"));
        }
        let desc_trimmed = rev.description.trim();
        if !desc_trimmed.is_empty() && desc_trimmed != headline {
            tip.push_str(&format!("\n\n{desc_trimmed}"));
        }
        if let Some(bd) = rev.byte_delta() {
            tip.push_str(&format!("\nSize delta: {}", format_byte_delta(bd)));
        }
        ui.label(tip);
    });
    resp
}

// ---------------------------------------------------------------------------
// Component 3: Full Interactive In-Place Visual Delta Inspector
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn paint_delta_inspector(
    ui: &mut Ui,
    rev: &FileRevision,
    delta: Option<&DeltaResult>,
    service: &mut DeltaService,
    state: &mut DeltaInspectorState,
    avail_h: f32,
    chrome: DeltaChromeMode,
    p: theme::Palette,
    dark: bool,
) {
    let active_key = rev.delta_key();
    // Scope filter, inspect mode, preview slots & image viewport cleanly per revision
    // so users can never be stranded on stale state from another file/revision.
    if state.last_rev_id != Some(rev.id) {
        state.last_rev_id = Some(rev.id);
        state.filter.clear();
        state.filter_cache.clear();
        state.inspect_mode = None;
        state.preview_side = PreviewSide::After;
        state.pending_section_scroll = None;
        for slot in &mut state.preview_slots {
            if slot.as_ref().is_some_and(|s| s.key != active_key) {
                *slot = None;
            }
        }
        state.image_zoom = 1.0_f32;
        state.image_pan = Vec2::ZERO;
        state.wipe_dragging = false;
        state.prev_image_hud_rect = None;
        state.prev_image_hud_key = None;
        state.single_image_backing = None;
    }
    if !state.wipe_pos.is_finite() || state.wipe_pos <= 0.01_f32 {
        state.wipe_pos = 0.5_f32;
    }
    if !state.onion_alpha.is_finite() {
        state.onion_alpha = 0.5_f32;
    }
    if !state.image_zoom.is_finite() || state.image_zoom < IMAGE_MIN_ZOOM {
        state.image_zoom = 1.0_f32;
    }

    let compact = chrome == DeltaChromeMode::CompactEmbedded;
    let total_h = avail_h.max(160.0_f32);
    let avail_w = ui.available_width().max(200.0_f32);
    let fmt_pres = format_presentation_for(rev, delta);
    let fmt_tag = fmt_pres.tag;
    let fmt_tone = fmt_pres.color;
    let rev_badge = rev.rev_badge();

    let preview_payload = delta.and_then(|res| DeltaVisual::preview(&res.visual));
    let has_diff_view = delta.is_some_and(delta_has_diff_view);
    let can_toggle_mode = preview_payload.is_some() && has_diff_view;
    let mut active_mode = match preview_payload {
        Some(payload) if can_toggle_mode => state.inspect_mode.unwrap_or_else(|| {
            match &payload.default_mode {
                DefaultInspectMode::PreviewFirst => InspectMode::Preview,
                DefaultInspectMode::DiffFirst => InspectMode::Diff,
            }
        }),
        Some(_) => InspectMode::Preview,
        None => InspectMode::Diff,
    };
    let has_before_preview = preview_payload.is_some_and(|pl| pl.before.is_some());
    if !has_before_preview && state.preview_side == PreviewSide::Before {
        state.preview_side = PreviewSide::After;
    }

    ui.allocate_ui_with_layout(
        vec2(avail_w, total_h),
        egui::Layout::top_down(Align::Min),
        |ui| {
            ui.set_width(avail_w);
            ui.set_min_height(total_h);
            ui.spacing_mut().item_spacing.y = if compact { 4.0_f32 } else { 5.0_f32 };
            let inspector_bottom = ui.cursor().min.y + total_h;

            // Single unified header bar (26px Full, 24px CompactEmbedded, controls-only/0px Headerless)
            match chrome {
                DeltaChromeMode::Headerless => {
                    let show_side_now =
                        active_mode == InspectMode::Preview && has_before_preview;
                    if can_toggle_mode || show_side_now {
                        let headerless_compact = avail_w < 220.0_f32;
                        ui.allocate_ui_with_layout(
                            vec2(avail_w, 22.0_f32),
                            egui::Layout::right_to_left(Align::Center),
                            |ui| {
                                ui.set_min_height(22.0_f32);
                                ui.spacing_mut().item_spacing.x = 5.0_f32;
                                if can_toggle_mode {
                                    if let Some(next) = paint_inspect_mode_toggle(
                                        ui,
                                        active_mode,
                                        headerless_compact,
                                        p,
                                        dark,
                                    ) {
                                        state.inspect_mode = Some(next);
                                        active_mode = next;
                                    }
                                }
                                if active_mode == InspectMode::Preview && has_before_preview {
                                    if let Some(side) = paint_preview_side_toggle(
                                        ui,
                                        state.preview_side,
                                        headerless_compact,
                                        p,
                                        dark,
                                    ) {
                                        state.preview_side = side;
                                    }
                                }
                            },
                        );
                    }
                }
                DeltaChromeMode::Full | DeltaChromeMode::CompactEmbedded => {
                    let headline_tip = delta
                        .map(|d| d.headline.trim())
                        .filter(|s| !s.is_empty());
                    let allow_filter = chrome == DeltaChromeMode::Full
                        || (chrome == DeltaChromeMode::CompactEmbedded && avail_w >= 260.0_f32);

                    if compact && avail_w < 380.0_f32 {
                        // Two tidy compact rows so narrow drawers (~270–379px) never crush
                        // filenames or abbreviate `After | Before` to cryptic `A | B`.
                        let row1_h = 20.0_f32;
                        let row2_h = 20.0_f32;
                        let pre_show_side =
                            active_mode == InspectMode::Preview && has_before_preview;
                        let pre_filter_spec = if allow_filter {
                            active_diff_filter_spec(delta, active_mode)
                                .filter(|(cnt, _)| *cnt > 8 || !state.filter.is_empty())
                        } else {
                            None
                        };
                        let pre_toggles =
                            usize::from(can_toggle_mode) + usize::from(pre_show_side);
                        let chip_cap = if pre_filter_spec.is_some() {
                            if can_toggle_mode && avail_w < 295.0_f32 {
                                1
                            } else {
                                2
                            }
                        } else if pre_toggles >= 2 && avail_w < 225.0_f32 {
                            0
                        } else if pre_toggles >= 2 && avail_w < 258.0_f32 {
                            1
                        } else {
                            2
                        };
                        let show_row2 = can_toggle_mode
                            || pre_show_side
                            || pre_filter_spec.is_some()
                            || (chip_cap > 0 && has_visible_header_chip(rev, delta, fmt_pres));

                        ui.vertical(|ui| {
                            ui.set_width(avail_w);
                            ui.spacing_mut().item_spacing.y = 2.0_f32;

                            // Row 1: [FMT] + untruncated filename + v2→v3
                            ui.allocate_ui_with_layout(
                                vec2(avail_w, row1_h),
                                egui::Layout::left_to_right(Align::Center),
                                |ui| {
                                    ui.set_width(avail_w);
                                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                                    paint_micro_inline_pill(ui, fmt_tag, fmt_tone, true, p);
                                    let badge_reserve =
                                        measure_micro_pill_w(ui, &rev_badge, true) + 6.0_f32;
                                    let path_cap =
                                        (ui.available_width() - badge_reserve).max(40.0_f32);
                                    let fitted_name = theme::elide_filename_to_width(
                                        ui,
                                        rev.short_name(),
                                        path_cap,
                                        |s| design::semibold(s, 12.0_f32).color(p.text),
                                    );
                                    let lbl = paint_bounded_label(
                                        ui,
                                        design::semibold(fitted_name.as_ref(), 12.0_f32)
                                            .color(p.text),
                                        path_cap + 1.0_f32,
                                        row1_h,
                                    );
                                    let tip = match headline_tip {
                                        Some(h) => format!("{}\n{h}", rev.current.path),
                                        None => rev.current.path.clone(),
                                    };
                                    lbl.on_hover_text(tip);
                                    paint_micro_inline_pill(ui, &rev_badge, p.muted, true, p);
                                },
                            );

                            // Row 2: deduped change chips | filter + [After | Before] + [Preview | Diff]
                            if show_row2 {
                                egui::Sides::new()
                                    .height(row2_h)
                                    .spacing(4.0_f32)
                                    .shrink_left()
                                    .show(
                                        ui,
                                        |ui| {
                                            ui.spacing_mut().item_spacing.x = 4.0_f32;
                                            paint_header_chips(
                                                ui, rev, delta, fmt_pres, chip_cap, false, p,
                                            );
                                        },
                                        |ui| {
                                            ui.spacing_mut().item_spacing.x = 4.0_f32;
                                            if can_toggle_mode {
                                                if let Some(next) = paint_inspect_mode_toggle(
                                                    ui,
                                                    active_mode,
                                                    true,
                                                    p,
                                                    dark,
                                                ) {
                                                    state.inspect_mode = Some(next);
                                                    active_mode = next;
                                                }
                                            }
                                            let show_side = active_mode == InspectMode::Preview
                                                && has_before_preview;
                                            if show_side {
                                                if let Some(side) = paint_preview_side_toggle(
                                                    ui,
                                                    state.preview_side,
                                                    true,
                                                    p,
                                                    dark,
                                                ) {
                                                    state.preview_side = side;
                                                }
                                            }
                                            let filter_spec = if allow_filter {
                                                active_diff_filter_spec(delta, active_mode).filter(
                                                    |(cnt, _)| *cnt > 8 || !state.filter.is_empty(),
                                                )
                                            } else {
                                                None
                                            };
                                            if let Some((_, hint)) = filter_spec {
                                                let fw = if avail_w < 300.0_f32 && can_toggle_mode
                                                {
                                                    86.0_f32
                                                } else {
                                                    106.0_f32
                                                };
                                                paint_compact_filter_input(
                                                    ui,
                                                    &mut state.filter,
                                                    ("delta-header-filter", rev.id),
                                                    fw,
                                                    hint,
                                                    p,
                                                );
                                            }
                                        },
                                    );
                            }
                        });
                    } else {
                        let header_h = if compact { 24.0_f32 } else { 26.0_f32 };
                        egui::Sides::new()
                            .height(header_h)
                            .spacing(6.0_f32)
                            .shrink_left()
                            .show(
                                ui,
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                                    paint_micro_inline_pill(ui, fmt_tag, fmt_tone, true, p);
                                    let path_text = if compact {
                                        rev.short_name()
                                    } else {
                                        rev.current.path.as_str()
                                    };
                                    let badge_reserve =
                                        measure_micro_pill_w(ui, &rev_badge, true) + 6.0_f32;
                                    let path_cap =
                                        (ui.available_width() - badge_reserve).max(40.0_f32);
                                    let path_sz = if compact { 12.0_f32 } else { 12.8_f32 };
                                    let fitted_path = theme::elide_filename_to_width(
                                        ui,
                                        path_text,
                                        path_cap,
                                        |s| design::semibold(s, path_sz).color(p.text),
                                    );
                                    let was_elided = fitted_path.as_ref() != path_text;
                                    let lbl = paint_bounded_label(
                                        ui,
                                        design::semibold(fitted_path.as_ref(), path_sz)
                                            .color(p.text),
                                        path_cap + 1.0_f32,
                                        header_h,
                                    );
                                    if compact
                                        || was_elided
                                        || rev.current.path.len() > 36
                                        || headline_tip.is_some()
                                    {
                                        let tip = match headline_tip {
                                            Some(h) => format!("{}\n{h}", rev.current.path),
                                            None => rev.current.path.clone(),
                                        };
                                        lbl.on_hover_text(tip);
                                    }
                                    paint_micro_inline_pill(ui, &rev_badge, p.muted, true, p);
                                },
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0_f32;
                                    // Anchor `[Preview | Diff]` at the far right so toggling never jumps horizontally.
                                    if can_toggle_mode {
                                        if let Some(next) = paint_inspect_mode_toggle(
                                            ui,
                                            active_mode,
                                            compact,
                                            p,
                                            dark,
                                        ) {
                                            state.inspect_mode = Some(next);
                                            active_mode = next;
                                        }
                                    }
                                    let show_side =
                                        active_mode == InspectMode::Preview && has_before_preview;
                                    if show_side {
                                        if let Some(side) = paint_preview_side_toggle(
                                            ui,
                                            state.preview_side,
                                            compact,
                                            p,
                                            dark,
                                        ) {
                                            state.preview_side = side;
                                        }
                                    }
                                    let filter_spec = if allow_filter {
                                        active_diff_filter_spec(delta, active_mode)
                                            .filter(|(cnt, _)| *cnt > 8 || !state.filter.is_empty())
                                    } else {
                                        None
                                    };
                                    if let Some((_, hint)) = filter_spec {
                                        let fw = if compact || avail_w < 540.0_f32 {
                                            112.0_f32
                                        } else {
                                            146.0_f32
                                        };
                                        paint_compact_filter_input(
                                            ui,
                                            &mut state.filter,
                                            ("delta-header-filter", rev.id),
                                            fw,
                                            hint,
                                            p,
                                        );
                                    }
                                    let chip_cap = if compact {
                                        let toggles = usize::from(can_toggle_mode)
                                            + usize::from(show_side);
                                        if (filter_spec.is_some() && avail_w < 480.0_f32)
                                            || (toggles >= 2 && avail_w < 440.0_f32)
                                        {
                                            1
                                        } else {
                                            2
                                        }
                                    } else if filter_spec.is_some() && avail_w < 640.0_f32 {
                                        2
                                    } else {
                                        3
                                    };
                                    paint_header_chips(ui, rev, delta, fmt_pres, chip_cap, true, p);
                                },
                            );

                        // 1-line human change headline beneath the file header in Full mode.
                        if chrome == DeltaChromeMode::Full {
                            if let Some(headline) = headline_tip {
                                let headline_h = 17.0_f32;
                                ui.allocate_ui_with_layout(
                                    vec2(avail_w, headline_h),
                                    egui::Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.set_width(avail_w);
                                        paint_bounded_label(
                                            ui,
                                            RichText::new(headline).size(11.5_f32).color(p.muted),
                                            avail_w,
                                            headline_h,
                                        )
                                        .on_hover_text(headline);
                                    },
                                );
                            }
                        }
                    }
                }
            }

            let body_h = (inspector_bottom - ui.cursor().min.y).max(110.0_f32);

            match delta.map(|d| &d.visual) {
                Some(DeltaVisual::Kicad(kdiff)) => {
                    paint_kicad_inspector_body(
                        ui,
                        rev,
                        kdiff,
                        &mut state.kicad,
                        &mut state.filter,
                        &mut state.filter_cache,
                        body_h,
                        compact,
                        p,
                    );
                }
                Some(DeltaVisual::Image(img)) => {
                    if active_mode == InspectMode::Preview {
                        if let Some(ref payload) = img.preview {
                            paint_preview_shell_body(
                                ui, rev, &active_key, payload, None, service, state, body_h,
                                chrome, p, dark,
                            );
                        } else {
                            paint_image_inspector_body(
                                ui, rev, img, service, state, body_h, compact, p, dark,
                            );
                        }
                    } else {
                        paint_image_inspector_body(
                            ui, rev, img, service, state, body_h, compact, p, dark,
                        );
                    }
                }
                Some(DeltaVisual::Metrics(m)) => {
                    if active_mode == InspectMode::Preview {
                        if let Some(ref payload) = m.preview {
                            paint_preview_shell_body(
                                ui, rev, &active_key, payload, None, service, state, body_h,
                                chrome, p, dark,
                            );
                        } else {
                            paint_metrics_inspector_body(
                                ui,
                                rev,
                                m,
                                &mut state.filter,
                                &mut state.filter_cache,
                                body_h,
                                compact,
                                p,
                                dark,
                            );
                        }
                    } else {
                        paint_metrics_inspector_body(
                            ui,
                            rev,
                            m,
                            &mut state.filter,
                            &mut state.filter_cache,
                            body_h,
                            compact,
                            p,
                            dark,
                        );
                    }
                }
                Some(DeltaVisual::Code(c)) => {
                    paint_code_inspector_body(
                        ui,
                        rev,
                        c,
                        &mut state.filter,
                        &mut state.filter_cache,
                        body_h,
                        compact,
                        p,
                        dark,
                    );
                }
                Some(DeltaVisual::Document(d)) => {
                    paint_document_inspector_body(
                        ui,
                        rev,
                        &active_key,
                        d,
                        active_mode,
                        service,
                        state,
                        body_h,
                        chrome,
                        p,
                        dark,
                    );
                }
                Some(DeltaVisual::Archive(a)) => {
                    paint_archive_inspector_body(
                        ui,
                        rev,
                        a,
                        &mut state.filter,
                        &mut state.filter_cache,
                        body_h,
                        compact,
                        p,
                    );
                }
                Some(DeltaVisual::RichPreview(r)) => {
                    if active_mode == InspectMode::Diff {
                        if let Some(ref c) = r.secondary_hunks {
                            paint_code_inspector_body(
                                ui,
                                rev,
                                c,
                                &mut state.filter,
                                &mut state.filter_cache,
                                body_h,
                                compact,
                                p,
                                dark,
                            );
                        } else if let Some(ref a) = r.secondary_archive {
                            paint_archive_inspector_body(
                                ui,
                                rev,
                                a,
                                &mut state.filter,
                                &mut state.filter_cache,
                                body_h,
                                compact,
                                p,
                            );
                        } else {
                            paint_preview_shell_body(
                                ui,
                                rev,
                                &active_key,
                                &r.preview,
                                None,
                                service,
                                state,
                                body_h,
                                chrome,
                                p,
                                dark,
                            );
                        }
                    } else {
                        paint_preview_shell_body(
                            ui,
                            rev,
                            &active_key,
                            &r.preview,
                            None,
                            service,
                            state,
                            body_h,
                            chrome,
                            p,
                            dark,
                        );
                    }
                }
                Some(DeltaVisual::SummaryOnly { detail }) => {
                    paint_summary_only_body(ui, rev, delta, detail, body_h, p, dark);
                }
                None => {
                    paint_loading_body(ui, rev, body_h, p, dark);
                }
            }
        },
    );
}

fn chip_duplicates_format(
    chip_text: &str,
    fmt_pres: FormatPresentation,
    visual: &DeltaVisual,
) -> bool {
    let t = chip_text.trim();
    if t.is_empty() {
        return true;
    }
    if t.eq_ignore_ascii_case(fmt_pres.tag)
        || t.eq_ignore_ascii_case(fmt_pres.display_name)
    {
        return true;
    }
    match visual {
        DeltaVisual::Metrics(m)
            if !m.format_label.eq_ignore_ascii_case("Report")
                && t.eq_ignore_ascii_case(&m.format_label) =>
        {
            true
        }
        DeltaVisual::Document(d) if t.eq_ignore_ascii_case(&d.format_label) => true,
        DeltaVisual::RichPreview(r) if t.eq_ignore_ascii_case(&r.format_label) => true,
        _ => {
            (t.eq_ignore_ascii_case("Notebook") && fmt_pres.tag.eq_ignore_ascii_case("IPYNB"))
                || (t.eq_ignore_ascii_case("Text") && fmt_pres.tag.eq_ignore_ascii_case("TXT"))
        }
    }
}

fn has_visible_header_chip(
    rev: &FileRevision,
    delta: Option<&DeltaResult>,
    fmt_pres: FormatPresentation,
) -> bool {
    if let Some(res) = delta {
        res.chips
            .iter()
            .any(|(txt, _)| !chip_duplicates_format(txt, fmt_pres, &res.visual))
    } else {
        rev.byte_delta().is_some()
    }
}

fn paint_header_chips(
    ui: &mut Ui,
    rev: &FileRevision,
    delta: Option<&DeltaResult>,
    fmt_pres: FormatPresentation,
    chip_cap: usize,
    reverse_order: bool,
    p: theme::Palette,
) {
    if chip_cap == 0 {
        return;
    }
    if let Some(res) = delta {
        let cap = chip_cap.min(4);
        let mut visible: [Option<&(String, Color32)>; 4] = [None; 4];
        let mut count = 0usize;
        for chip in &res.chips {
            if !chip_duplicates_format(&chip.0, fmt_pres, &res.visual) {
                visible[count] = Some(chip);
                count += 1;
                if count >= cap {
                    break;
                }
            }
        }
        if reverse_order {
            for chip in visible[..count].iter().rev().flatten() {
                paint_micro_inline_pill(ui, &chip.0, chip.1, true, p);
            }
        } else {
            for chip in visible[..count].iter().flatten() {
                paint_micro_inline_pill(ui, &chip.0, chip.1, true, p);
            }
        }
    } else if let Some(bd) = rev.byte_delta() {
        let tone = if bd > 0 {
            theme::GREEN
        } else if bd < 0 {
            theme::CORAL
        } else {
            p.muted
        };
        paint_micro_inline_pill(ui, &format_byte_delta(bd), tone, true, p);
    }
}

fn delta_has_diff_view(res: &DeltaResult) -> bool {
    match &res.visual {
        DeltaVisual::Document(_)
        | DeltaVisual::Metrics(_)
        | DeltaVisual::Kicad(_)
        | DeltaVisual::Code(_)
        | DeltaVisual::Archive(_) => true,
        DeltaVisual::Image(img) => image_has_both_revisions(img),
        DeltaVisual::RichPreview(r) => {
            r.secondary_hunks.is_some() || r.secondary_archive.is_some()
        }
        DeltaVisual::SummaryOnly { .. } => false,
    }
}

fn active_diff_filter_spec(
    delta: Option<&DeltaResult>,
    mode: InspectMode,
) -> Option<(usize, &'static str)> {
    if mode != InspectMode::Diff {
        return None;
    }
    match &delta?.visual {
        DeltaVisual::Metrics(m) => Some((m.rows.len(), "Filter keys…")),
        DeltaVisual::Code(c) => Some((c.hunks.len(), "Filter diff…")),
        DeltaVisual::Document(d) => Some((d.hunks.len(), "Filter diff…")),
        DeltaVisual::Archive(a) => {
            let total = a
                .added
                .len()
                .saturating_add(a.modified.len())
                .saturating_add(a.removed.len());
            Some((total, "Filter entries…"))
        }
        DeltaVisual::RichPreview(r) => {
            if let Some(c) = &r.secondary_hunks {
                Some((c.hunks.len(), "Filter diff…"))
            } else if let Some(a) = &r.secondary_archive {
                let total = a
                    .added
                    .len()
                    .saturating_add(a.modified.len())
                    .saturating_add(a.removed.len());
                Some((total, "Filter entries…"))
            } else {
                None
            }
        }
        DeltaVisual::Kicad(_)
        | DeltaVisual::Image(_)
        | DeltaVisual::SummaryOnly { .. } => None,
    }
}

fn paint_inspect_mode_toggle(
    ui: &mut Ui,
    active: InspectMode,
    compact: bool,
    p: theme::Palette,
    dark: bool,
) -> Option<InspectMode> {
    let idx = match active {
        InspectMode::Preview => 0,
        InspectMode::Diff => 1,
    };
    let clicked = paint_segmented_micro_toggle(
        ui,
        idx,
        ("Preview", "Rich rendered preview"),
        ("Diff", "Structured / source diff"),
        compact,
        p,
        dark,
    )?;
    Some(if clicked == 0 {
        InspectMode::Preview
    } else {
        InspectMode::Diff
    })
}

fn paint_preview_side_toggle(
    ui: &mut Ui,
    active: PreviewSide,
    compact: bool,
    p: theme::Palette,
    dark: bool,
) -> Option<PreviewSide> {
    let idx = match active {
        PreviewSide::After => 0,
        PreviewSide::Before => 1,
    };
    let clicked = paint_segmented_micro_toggle(
        ui,
        idx,
        ("After", "Inspect current (after) revision"),
        ("Before", "Inspect previous (before) revision"),
        compact,
        p,
        dark,
    )?;
    Some(if clicked == 0 {
        PreviewSide::After
    } else {
        PreviewSide::Before
    })
}

fn paint_segmented_micro_toggle(
    ui: &mut Ui,
    active_idx: usize,
    first: (&str, &str),
    second: (&str, &str),
    compact: bool,
    p: theme::Palette,
    dark: bool,
) -> Option<usize> {
    let btn_h = if compact { 17.0_f32 } else { 18.0_f32 };
    let font_sz = 10.0_f32;
    let pad_x = if compact { 5.0_f32 } else { 6.5_f32 };
    let frame_margin = 1.0_f32;
    let gap = 1.0_f32;

    let layout_galley = |ui: &Ui, label: &str, bold: bool, fg: Color32| {
        let rt = if bold {
            design::mono_bold(label, font_sz).color(fg)
        } else {
            RichText::new(label).monospace().size(font_sz).color(fg)
        };
        WidgetText::from(rt).into_galley(
            ui,
            Some(TextWrapMode::Extend),
            f32::INFINITY,
            TextStyle::Button,
        )
    };

    // Measure exact intrinsic segment widths using max(bold, regular) metrics so
    // toggling active state never shifts the capsule horizontally.
    let seg_specs = [first, second];
    let mut seg_widths = [0.0_f32; 2];
    for (slot, (label, _)) in seg_widths.iter_mut().zip(seg_specs) {
        let bold_w = layout_galley(ui, label, true, Color32::TRANSPARENT).size().x;
        let reg_w = layout_galley(ui, label, false, Color32::TRANSPARENT).size().x;
        *slot = (bold_w.max(reg_w) + pad_x * 2.0_f32).ceil();
    }

    let total_w = frame_margin * 2.0_f32 + seg_widths[0] + gap + seg_widths[1];
    let total_h = frame_margin * 2.0_f32 + btn_h;

    // Allocate ONLY the exact compact capsule rect (never nested `Frame`/`with_layout`,
    // which claims 100% of `available_width()` inside `right_to_left` / `egui::Sides`).
    let (base_id, outer_rect) = ui.allocate_space(vec2(total_w, total_h));
    if !ui.is_rect_visible(outer_rect) {
        return None;
    }

    let seg0_rect = Rect::from_min_size(
        pos2(
            outer_rect.left() + frame_margin,
            outer_rect.top() + frame_margin,
        ),
        vec2(seg_widths[0], btn_h),
    );
    let seg1_rect = Rect::from_min_size(
        pos2(seg0_rect.right() + gap, outer_rect.top() + frame_margin),
        vec2(seg_widths[1], btn_h),
    );
    let seg_rects = [seg0_rect, seg1_rect];

    // Hit-test both segments first so hover states paint on the same frame.
    let mut picked = None;
    let mut hovered = [false; 2];
    for (i, ((hov, (_, tip)), seg_rect)) in hovered
        .iter_mut()
        .zip(seg_specs)
        .zip(seg_rects)
        .enumerate()
    {
        let resp = ui
            .interact(seg_rect, base_id.with(i), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(tip);
        *hov = resp.hovered();
        if resp.clicked() && i != active_idx {
            picked = Some(i);
        }
    }

    // Paint capsule and both segments in deterministic left-to-right order.
    let ui_ref: &Ui = ui;
    let painter = ui_ref.painter();
    painter.rect(
        outer_rect,
        CornerRadius::same(6),
        p.plinth,
        Stroke::new(
            0.75_f32,
            if dark {
                p.hairline
            } else {
                light_plinth_border(p)
            },
        ),
        StrokeKind::Inside,
    );

    for (i, (((label, _), seg_rect), is_hovered)) in seg_specs
        .into_iter()
        .zip(seg_rects)
        .zip(hovered)
        .enumerate()
    {
        let is_active = i == active_idx;
        let fill = if is_active {
            if dark {
                p.panel.lerp_to_gamma(p.accent, 0.16_f32)
            } else {
                p.panel
            }
        } else if is_hovered {
            if dark {
                p.plinth.lerp_to_gamma(p.hover, 0.55_f32)
            } else {
                p.plinth.lerp_to_gamma(p.panel, 0.45_f32)
            }
        } else {
            Color32::TRANSPARENT
        };
        let fg = if is_active {
            if dark {
                p.ink_on(p.accent, fill)
            } else {
                p.text
            }
        } else if is_hovered {
            p.text
        } else {
            p.muted
        };
        let stroke = if is_active {
            Stroke::new(
                0.75_f32,
                if dark {
                    p.border_for(p.accent)
                } else {
                    p.border_for(p.muted)
                },
            )
        } else {
            Stroke::NONE
        };

        if fill != Color32::TRANSPARENT || stroke != Stroke::NONE {
            painter.rect(
                seg_rect,
                CornerRadius::same(4),
                fill,
                stroke,
                StrokeKind::Inside,
            );
        }

        let galley = layout_galley(ui_ref, label, is_active, fg);
        let gsz = galley.size();
        painter.galley(
            pos2(
                seg_rect.center().x - gsz.x * 0.5_f32,
                seg_rect.center().y - gsz.y * 0.5_f32,
            ),
            galley,
            fg,
        );
    }

    picked
}

// ---------------------------------------------------------------------------
// Hosted Preview Shell Cache (`ViewerShell` with `ShellChrome::BodyOnly`)
// ---------------------------------------------------------------------------

enum PreviewSlotState<'a> {
    Ready(&'a mut ViewerShell),
    Loading { byte_len: u64 },
    Failed { digest: String, byte_len: u64 },
    TooLarge { byte_len: u64 },
}

#[allow(clippy::too_many_arguments)]
fn ensure_preview_shell<'a>(
    slots: &'a mut [Option<PreviewSlot>; 2],
    rev: &FileRevision,
    key: &DeltaKey,
    payload: &PreviewPayload,
    section_markers: Option<&[SectionChangeMarker]>,
    service: &mut DeltaService,
    ctx: &egui::Context,
    side: PreviewSide,
) -> PreviewSlotState<'a> {
    let slot_idx: usize = match side {
        PreviewSide::After => 0,
        PreviewSide::Before => 1,
    };
    let hit = slots[slot_idx]
        .as_ref()
        .is_some_and(|s| s.key == *key && s.side == side);

    if !hit {
        let src_bytes = match side {
            PreviewSide::After => &payload.after,
            PreviewSide::Before => payload.before.as_ref().unwrap_or(&payload.after),
        };
        let bytes_arc: Arc<[u8]> = match src_bytes {
            PreviewBytes::Inline(arc) => Arc::clone(arc),
            PreviewBytes::Deferred { digest, byte_len } => {
                if *byte_len > PREVIEW_MAX_BYTES {
                    return PreviewSlotState::TooLarge {
                        byte_len: *byte_len,
                    };
                }
                let max_bytes = usize::try_from(PREVIEW_MAX_BYTES).unwrap_or(usize::MAX);
                match service.get_or_request_blob_state(digest, max_bytes, ctx) {
                    BlobFetchState::Ready(arc) => arc,
                    BlobFetchState::Loading => {
                        return PreviewSlotState::Loading {
                            byte_len: *byte_len,
                        };
                    }
                    BlobFetchState::Failed => {
                        return PreviewSlotState::Failed {
                            digest: digest.clone(),
                            byte_len: *byte_len,
                        };
                    }
                    BlobFetchState::TooLarge => {
                        return PreviewSlotState::TooLarge {
                            byte_len: *byte_len,
                        };
                    }
                }
            }
        };

        let side_salt: u8 = match side {
            PreviewSide::After => 0,
            PreviewSide::Before => 1,
        };
        let (display_name, probe, preferred_renderer) = if side == PreviewSide::Before {
            let before_name = rev
                .previous
                .as_ref()
                .map(|prev| {
                    let trimmed = prev.path.trim_end_matches(['/', '\\']);
                    trimmed
                        .rsplit(['/', '\\'])
                        .next()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(rev.short_name())
                })
                .unwrap_or_else(|| rev.short_name())
                .to_owned();
            let before_mime = rev
                .previous
                .as_ref()
                .map(|prev| prev.media.trim())
                .filter(|m| !m.is_empty());
            let before_probe = probe_bytes(&before_name, bytes_arc.as_ref(), before_mime);
            let preferred = if before_probe.format_id == payload.probe.format_id {
                payload.preferred_renderer.as_deref()
            } else {
                None
            };
            (before_name, before_probe, preferred)
        } else {
            (
                rev.short_name().to_owned(),
                payload.probe.clone(),
                payload.preferred_renderer.as_deref(),
            )
        };
        let input = RenderInput {
            path: None,
            display_name,
            probe,
            bytes: Some(bytes_arc),
            allow_adjacent_resources: false,
        };
        let mut shell = ViewerShell::new()
            .with_chrome(ShellChrome::BodyOnly)
            .with_id_salt(("delta-preview", rev.id, side_salt));
        shell.open_input(
            input,
            preferred_renderer,
            RenderProfile::InlineBounded {
                max_bytes: PREVIEW_MAX_BYTES,
            },
        );
        if side == PreviewSide::After {
            if let Some(markers) = section_markers {
                if !markers.is_empty() {
                    let mapped: Vec<(usize, SectionMarkerTone)> = markers
                        .iter()
                        .map(|m| {
                            let tone = match &m.kind {
                                SectionChangeKind::Added => SectionMarkerTone::Added,
                                SectionChangeKind::Modified => SectionMarkerTone::Modified,
                            };
                            (m.ordinal, tone)
                        })
                        .collect();
                    shell.set_section_markers(&mapped);
                }
            }
        }
        slots[slot_idx] = Some(PreviewSlot {
            key: key.clone(),
            side,
            shell,
        });
    }

    match slots[slot_idx].as_mut() {
        Some(slot) => PreviewSlotState::Ready(&mut slot.shell),
        None => PreviewSlotState::Loading { byte_len: 0 },
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_preview_shell_body(
    ui: &mut Ui,
    rev: &FileRevision,
    key: &DeltaKey,
    payload: &PreviewPayload,
    section_markers: Option<&[SectionChangeMarker]>,
    service: &mut DeltaService,
    state: &mut DeltaInspectorState,
    preview_h: f32,
    chrome: DeltaChromeMode,
    p: theme::Palette,
    dark: bool,
) {
    let effective_side = match state.preview_side {
        PreviewSide::Before if payload.before.is_some() => PreviewSide::Before,
        _ => PreviewSide::After,
    };
    match ensure_preview_shell(
        &mut state.preview_slots,
        rev,
        key,
        payload,
        section_markers,
        service,
        ui.ctx(),
        effective_side,
    ) {
        PreviewSlotState::Ready(shell) => {
            if effective_side == PreviewSide::After {
                if let Some((scroll_key, ord)) = state.pending_section_scroll.as_ref() {
                    if scroll_key == key {
                        let target = *ord;
                        state.pending_section_scroll = None;
                        shell.scroll_to_section(target);
                    }
                }
            }
            render_viewer_shell_body(ui, shell, preview_h, chrome);
        }
        PreviewSlotState::Loading { byte_len } => {
            paint_preview_loading_body(ui, rev, payload, byte_len, preview_h, p, dark);
        }
        PreviewSlotState::Failed { digest, byte_len } => {
            if paint_preview_failed_body(ui, rev, payload, byte_len, preview_h, p, dark) {
                service.retry_blob(&digest);
            }
        }
        PreviewSlotState::TooLarge { byte_len } => {
            paint_preview_oversize_body(ui, rev, byte_len, preview_h, p, dark);
        }
    }
}

fn render_viewer_shell_body(
    ui: &mut Ui,
    shell: &mut ViewerShell,
    preview_h: f32,
    chrome: DeltaChromeMode,
) {
    let avail_w = ui.available_width().max(140.0_f32);
    let embedded = matches!(
        chrome,
        DeltaChromeMode::CompactEmbedded | DeltaChromeMode::Headerless
    );
    // ViewerShell's InlineBounded profile requires >=160px of inner height (below
    // 160px it falls back to 320px), so keep embedded preview slots >=165px to
    // accommodate the 4px top clearance without triggering the 320px fallback.
    let target_h = if embedded {
        preview_h.max(165.0_f32)
    } else {
        preview_h.max(80.0_f32)
    };
    let actions = ui
        .allocate_ui_with_layout(
            vec2(avail_w, target_h),
            egui::Layout::top_down(Align::Min),
            |ui| {
                ui.set_width(avail_w);
                ui.set_min_height(target_h);
                ui.set_max_height(target_h);
                let clip = Rect::from_min_size(ui.cursor().min, vec2(avail_w, target_h));
                ui.set_clip_rect(clip.intersect(ui.clip_rect()));
                if embedded {
                    ui.scope(|ui| {
                        let styles = &mut ui.style_mut().text_styles;
                        styles.insert(TextStyle::Body, FontId::proportional(12.5_f32));
                        styles.insert(TextStyle::Small, FontId::proportional(11.0_f32));
                        styles.insert(TextStyle::Monospace, FontId::monospace(11.0_f32));
                        styles.insert(
                            TextStyle::Heading,
                            FontId::new(16.5_f32, theme::font_display()),
                        );
                        ui.add_space(4.0_f32);
                        shell.ui(ui)
                    })
                    .inner
                } else {
                    shell.ui(ui)
                }
            },
        )
        .inner;
    for act in actions {
        if let ShellAction::CopyText(text) = act {
            ui.ctx().copy_text(text);
        }
    }
}

fn paint_preview_loading_body(
    ui: &mut Ui,
    rev: &FileRevision,
    payload: &PreviewPayload,
    byte_len: u64,
    body_h: f32,
    p: theme::Palette,
    dark: bool,
) {
    let avail_w = ui.available_width().max(140.0_f32);
    let card_h = body_h.min(124.0_f32).max(76.0_f32);
    let pres = payload.probe.presentation;
    egui::Frame::new()
        .fill(p.plinth)
        .stroke(Stroke::new(
            0.85_f32,
            if dark {
                p.hairline
            } else {
                light_plinth_border(p)
            },
        ))
        .corner_radius(CornerRadius::same(7))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width((avail_w - 24.0_f32).max(120.0_f32));
            ui.set_min_height((card_h - 20.0_f32).max(52.0_f32));
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0_f32;
                let (mono_rect, _) =
                    ui.allocate_exact_size(vec2(48.0_f32, 32.0_f32), Sense::hover());
                let painter = ui.painter().with_clip_rect(mono_rect);
                painter.rect(
                    mono_rect,
                    CornerRadius::same(4),
                    p.panel,
                    Stroke::new(
                        0.8_f32,
                        if dark {
                            p.border
                        } else {
                            p.border_for(p.muted)
                        },
                    ),
                    StrokeKind::Inside,
                );
                paint_monogram_mini_thumb(&painter, mono_rect, rev, pres.color, p, dark);

                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 3.0_f32;
                    ui.label(design::semibold("Loading preview…", 12.2_f32).color(p.text));
                    let meta = if byte_len > 0 {
                        format!(
                            "{} · {} · {}",
                            pres.display_name,
                            format_byte_size(byte_len),
                            rev.rev_badge()
                        )
                    } else {
                        format!("{} · {}", pres.display_name, rev.rev_badge())
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(meta)
                                .monospace()
                                .size(10.5_f32)
                                .color(p.muted),
                        )
                        .truncate(),
                    );
                });
            });
        });
}

fn paint_preview_failed_body(
    ui: &mut Ui,
    rev: &FileRevision,
    payload: &PreviewPayload,
    byte_len: u64,
    body_h: f32,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let avail_w = ui.available_width().max(140.0_f32);
    let card_h = body_h.min(136.0_f32).max(84.0_f32);
    let pres = payload.probe.presentation;
    let mut retry_clicked = false;
    egui::Frame::new()
        .fill(p.field)
        .stroke(Stroke::new(
            0.85_f32,
            if dark {
                p.hairline
            } else {
                p.border_for(p.muted)
            },
        ))
        .corner_radius(CornerRadius::same(7))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width((avail_w - 24.0_f32).max(120.0_f32));
            ui.set_min_height((card_h - 20.0_f32).max(58.0_f32));
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0_f32;
                let (mono_rect, _) =
                    ui.allocate_exact_size(vec2(48.0_f32, 32.0_f32), Sense::hover());
                let painter = ui.painter().with_clip_rect(mono_rect);
                painter.rect(
                    mono_rect,
                    CornerRadius::same(4),
                    p.plinth,
                    Stroke::new(
                        0.8_f32,
                        if dark {
                            p.border
                        } else {
                            light_plinth_border(p)
                        },
                    ),
                    StrokeKind::Inside,
                );
                paint_monogram_mini_thumb(&painter, mono_rect, rev, theme::CORAL, p, dark);

                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 4.0_f32;
                    ui.label(
                        design::semibold("Preview temporarily unavailable", 14.0_f32)
                            .color(p.text),
                    );
                    let detail = if byte_len > 0 {
                        format!(
                            "Could not load {} ({}) from workspace store · automatic retry scheduled.",
                            pres.display_name,
                            format_byte_size(byte_len)
                        )
                    } else {
                        format!(
                            "Could not load {} bytes from workspace store · automatic retry scheduled.",
                            pres.display_name
                        )
                    };
                    ui.add(
                        egui::Label::new(RichText::new(detail).size(11.0_f32).color(p.muted))
                            .wrap(),
                    );
                    let retry_fill = p.wash(p.accent);
                    let retry_ink = p.ink_on(p.accent, retry_fill);
                    if ui
                        .add(
                            egui::Button::new(
                                design::semibold("Retry now", 12.0_f32).color(retry_ink),
                            )
                            .fill(retry_fill)
                            .stroke(Stroke::new(0.8_f32, p.border_for(p.accent)))
                            .corner_radius(CornerRadius::same(5))
                            .small(),
                        )
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .clicked()
                    {
                        retry_clicked = true;
                    }
                });
            });
        });
    retry_clicked
}

fn paint_preview_oversize_body(
    ui: &mut Ui,
    rev: &FileRevision,
    byte_len: u64,
    body_h: f32,
    p: theme::Palette,
    dark: bool,
) {
    let avail_w = ui.available_width().max(140.0_f32);
    let card_h = body_h.min(124.0_f32).max(76.0_f32);
    egui::Frame::new()
        .fill(p.field)
        .stroke(Stroke::new(
            0.85_f32,
            if dark {
                p.hairline
            } else {
                p.border_for(p.muted)
            },
        ))
        .corner_radius(CornerRadius::same(7))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width((avail_w - 24.0_f32).max(120.0_f32));
            ui.set_min_height((card_h - 20.0_f32).max(52.0_f32));
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0_f32;
                let (mono_rect, _) =
                    ui.allocate_exact_size(vec2(48.0_f32, 32.0_f32), Sense::hover());
                let painter = ui.painter().with_clip_rect(mono_rect);
                painter.rect(
                    mono_rect,
                    CornerRadius::same(4),
                    p.plinth,
                    Stroke::new(
                        0.8_f32,
                        if dark {
                            p.border
                        } else {
                            light_plinth_border(p)
                        },
                    ),
                    StrokeKind::Inside,
                );
                paint_monogram_mini_thumb(&painter, mono_rect, rev, p.accent, p, dark);

                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 3.0_f32;
                    ui.label(
                        design::semibold("Inline preview cap exceeded", 12.2_f32).color(p.text),
                    );
                    let detail = if byte_len > 0 {
                        format!(
                            "{} exceeds the {} inline preview cap · open full viewer to inspect.",
                            format_byte_size(byte_len),
                            format_byte_size(PREVIEW_MAX_BYTES)
                        )
                    } else {
                        format!(
                            "File exceeds the {} inline preview cap · open full viewer to inspect.",
                            format_byte_size(PREVIEW_MAX_BYTES)
                        )
                    };
                    ui.add(
                        egui::Label::new(RichText::new(detail).size(11.0_f32).color(p.muted))
                            .wrap(),
                    );
                });
            });
        });
}
