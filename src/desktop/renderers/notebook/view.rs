//! Interactive Jupyter Notebook `RenderedView`, cell/output renderers, and attachment
//! resolution.

use super::parse::{
    append_ansi_span_with_query, build_ansi_layout_job, strip_outer_tex_delimiters,
    trim_trailing_empty_ansi_lines, AttachmentRef, CellKind, CellOutput, NotebookAttachment,
    NotebookCell, NotebookImage, ParsedNotebook, StreamKind,
};
use super::MAX_CELLS;
use crate::desktop::renderers::chrome_kit::{
    self, compact_seg_button, copy_button_with_feedback, neutral_pill, tinted_pill,
};
use crate::desktop::renderers::shell;
use crate::desktop::renderers::{
    MetadataChip, RenderedView, ShellAction, ViewCapabilities, ViewCommand,
};
use crate::desktop::{design, document, theme};
use eframe::egui::{self, Align, Color32, CornerRadius, FontId, Rect, RichText, Stroke, Ui};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const NOTEBOOK_MAX_W: f32 = 980.0;
const STREAM_COLLAPSE_LINES: usize = 60;
const OUTPUT_GALLEY_CACHE_CAP: usize = 512;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct OutputGalleyKey {
    cell_idx: usize,
    out_idx: usize,
    slot: u8,
    dark: bool,
    query_rev: u64,
    raw_tex: bool,
    width_bucket: u16,
}

#[derive(Default)]
struct OutputGalleyCache {
    epoch: u64,
    tick: u64,
    entries: HashMap<OutputGalleyKey, (u64, Arc<egui::Galley>)>,
}

impl OutputGalleyCache {
    fn sync_epoch(&mut self, epoch: u64) {
        if self.epoch != epoch {
            self.entries.clear();
            self.tick = 0;
            self.epoch = epoch;
        }
    }

    fn get_or_insert_with(
        &mut self,
        key: OutputGalleyKey,
        build: impl FnOnce() -> Arc<egui::Galley>,
    ) -> Arc<egui::Galley> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if let Some((last, galley)) = self.entries.get_mut(&key) {
            *last = tick;
            return Arc::clone(galley);
        }
        if self.entries.len() >= OUTPUT_GALLEY_CACHE_CAP {
            let mut ticks: Vec<u64> = self.entries.values().map(|(t, _)| *t).collect();
            let evict_n = OUTPUT_GALLEY_CACHE_CAP / 4;
            let (_, nth, _) = ticks.select_nth_unstable(evict_n);
            let cutoff = *nth;
            self.entries.retain(|_, (t, _)| *t > cutoff);
            if self.entries.len() >= OUTPUT_GALLEY_CACHE_CAP {
                self.entries.clear();
            }
        }
        let galley = build();
        self.entries.insert(key, (tick, Arc::clone(&galley)));
        galley
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CellFilter {
    All,
    Code,
    Markdown,
    WithOutputs,
}

fn estimate_cell_height(cell: &NotebookCell, output_open: bool) -> f32 {
    let lines = cell.line_count.clamp(1, 80) as f32;
    let body_h = match cell.kind {
        CellKind::Markdown => (lines * 21.0_f32).clamp(36.0_f32, 640.0_f32),
        CellKind::Code => (lines * 18.0_f32 + 16.0_f32).clamp(42.0_f32, 720.0_f32),
        CellKind::Raw => (lines * 18.0_f32 + 16.0_f32).clamp(40.0_f32, 480.0_f32),
    };
    let outputs_h = if output_open && !cell.outputs.is_empty() {
        (cell.outputs.len() as f32 * 96.0_f32).min(640.0_f32)
    } else {
        0.0_f32
    };
    match cell.kind {
        CellKind::Markdown => 20.0_f32 + body_h,
        _ => {
            // Card chrome + header strip + divider + body + outputs
            64.0_f32 + body_h + outputs_h
        }
    }
}

const NOTEBOOK_TEX_LRU_MAX_COUNT: usize = 16;
const NOTEBOOK_TEX_LRU_MAX_BYTES: usize = 48 * 1024 * 1024;

struct NotebookTextureEntry {
    tex: egui::TextureHandle,
    bytes: usize,
    last_used: u64,
}

#[derive(Default)]
struct NotebookTextureLru {
    tick: u64,
    total_bytes: usize,
    entries: HashMap<String, NotebookTextureEntry>,
}

impl NotebookTextureLru {
    fn get(&mut self, key: &str) -> Option<egui::TextureHandle> {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        let entry = self.entries.get_mut(key)?;
        entry.last_used = tick;
        Some(entry.tex.clone())
    }

    fn insert(&mut self, key: String, tex: egui::TextureHandle, bytes: usize) {
        if bytes > NOTEBOOK_TEX_LRU_MAX_BYTES {
            return;
        }
        if let Some(prev) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.bytes);
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= NOTEBOOK_TEX_LRU_MAX_COUNT
                || self.total_bytes.saturating_add(bytes) > NOTEBOOK_TEX_LRU_MAX_BYTES)
        {
            let oldest_key = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone());
            if let Some(k) = oldest_key {
                if let Some(removed) = self.entries.remove(&k) {
                    self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
                }
            } else {
                break;
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.insert(
            key,
            NotebookTextureEntry {
                tex,
                bytes,
                last_used: self.tick,
            },
        );
    }
}

pub(super) struct NotebookView {
    nb: ParsedNotebook,
    base_dir: Option<PathBuf>,
    hosted_chrome: bool,
    filter: CellFilter,
    outputs_expanded: bool,
    cell_output_overrides: HashSet<usize>,
    expanded_long_streams: HashSet<(usize, usize)>,
    raw_tex_outputs: HashSet<(usize, usize)>,
    wrap_code: bool,
    search_query: String,
    search_query_lower: String,
    query_rev: u64,
    visible_indices: Vec<usize>,
    match_indices: Vec<usize>,
    active_match: usize,
    pending_scroll_to_cell: Option<usize>,
    cell_heights: Vec<f32>,
    last_layout_key: (i32, bool, bool),
    output_galleys: OutputGalleyCache,
    image_textures: NotebookTextureLru,
}

impl NotebookView {
    pub(super) fn new(nb: ParsedNotebook, base_dir: Option<PathBuf>) -> Self {
        let cell_heights = nb
            .cells
            .iter()
            .map(|c| estimate_cell_height(c, true))
            .collect();
        let visible_indices = (0..nb.cells.len()).collect();
        Self {
            nb,
            base_dir,
            hosted_chrome: false,
            filter: CellFilter::All,
            outputs_expanded: true,
            cell_output_overrides: HashSet::new(),
            expanded_long_streams: HashSet::new(),
            raw_tex_outputs: HashSet::new(),
            wrap_code: false,
            search_query: String::new(),
            search_query_lower: String::new(),
            query_rev: 0,
            visible_indices,
            match_indices: Vec::new(),
            active_match: 0,
            pending_scroll_to_cell: None,
            cell_heights,
            last_layout_key: (0, false, true),
            output_galleys: OutputGalleyCache::default(),
            image_textures: NotebookTextureLru::default(),
        }
    }

    fn cell_matches_filter(&self, cell: &NotebookCell) -> bool {
        match self.filter {
            CellFilter::All => true,
            CellFilter::Code => cell.kind == CellKind::Code,
            CellFilter::Markdown => cell.kind == CellKind::Markdown,
            CellFilter::WithOutputs => !cell.outputs.is_empty(),
        }
    }

    fn rebuild_visible_cache(&mut self) {
        self.visible_indices.clear();
        self.match_indices.clear();
        let has_query = !self.search_query_lower.is_empty();
        for (idx, cell) in self.nb.cells.iter().enumerate() {
            if !self.cell_matches_filter(cell) {
                continue;
            }
            if has_query {
                if cell.matches_query(&self.search_query_lower) {
                    self.visible_indices.push(idx);
                    self.match_indices.push(idx);
                }
            } else {
                self.visible_indices.push(idx);
            }
        }
        if self.match_indices.is_empty() || self.active_match >= self.match_indices.len() {
            self.active_match = 0;
        }
    }

    fn set_find_query(&mut self, query: String) {
        if self.search_query == query {
            return;
        }
        self.search_query = query;
        self.search_query_lower = self.search_query.trim().to_lowercase();
        self.query_rev = self.query_rev.wrapping_add(1);
        self.active_match = 0;
        self.rebuild_visible_cache();
        self.pending_scroll_to_cell = self.match_indices.first().copied();
    }

    fn set_filter(&mut self, filter: CellFilter) {
        if self.filter == filter {
            return;
        }
        self.filter = filter;
        self.active_match = 0;
        self.rebuild_visible_cache();
        if !self.match_indices.is_empty() {
            self.pending_scroll_to_cell = self.match_indices.first().copied();
        }
    }

    fn reset_height_estimates(&mut self) {
        for (idx, cell) in self.nb.cells.iter().enumerate() {
            let overridden = self.cell_output_overrides.contains(&idx);
            let output_open = if self.outputs_expanded {
                !overridden
            } else {
                overridden
            };
            if let Some(slot) = self.cell_heights.get_mut(idx) {
                *slot = estimate_cell_height(cell, output_open);
            }
        }
    }

    fn toggle_cell_output(&mut self, cell_idx: usize) {
        if !self.cell_output_overrides.remove(&cell_idx) {
            self.cell_output_overrides.insert(cell_idx);
        }
        if let (Some(cell), Some(slot)) = (
            self.nb.cells.get(cell_idx),
            self.cell_heights.get_mut(cell_idx),
        ) {
            let overridden = self.cell_output_overrides.contains(&cell_idx);
            let output_open = if self.outputs_expanded {
                !overridden
            } else {
                overridden
            };
            *slot = estimate_cell_height(cell, output_open);
        }
    }
}

impl RenderedView for NotebookView {
    fn renderer_id(&self) -> &str {
        "builtin.notebook"
    }

    fn label(&self) -> &str {
        "Notebook"
    }

    fn capabilities(&self) -> ViewCapabilities {
        ViewCapabilities {
            searchable: true,
            copyable: true,
            zoomable: false,
            wrappable: true,
        }
    }

    fn on_command(&mut self, cmd: ViewCommand, ctx: &egui::Context) {
        match cmd {
            ViewCommand::Find(query) => {
                self.set_find_query(query);
            }
            ViewCommand::Copy => {
                ctx.copy_text(self.nb.all_code_source());
            }
            ViewCommand::ToggleWrap => {
                self.wrap_code = !self.wrap_code;
            }
            ViewCommand::ResetZoom => {}
        }
    }

    fn find_next(&mut self) {
        if self.match_indices.is_empty() {
            return;
        }
        self.active_match = (self.active_match + 1) % self.match_indices.len();
        self.pending_scroll_to_cell = Some(self.match_indices[self.active_match]);
    }

    fn find_prev(&mut self) {
        if self.match_indices.is_empty() {
            return;
        }
        self.active_match = if self.active_match == 0 {
            self.match_indices.len() - 1
        } else {
            self.active_match - 1
        };
        self.pending_scroll_to_cell = Some(self.match_indices[self.active_match]);
    }

    fn find_status(&self) -> Option<(usize, usize)> {
        if self.search_query_lower.is_empty() {
            return None;
        }
        let total = self.match_indices.len();
        if total == 0 {
            Some((0, 0))
        } else {
            Some((self.active_match.min(total - 1) + 1, total))
        }
    }

    fn set_hosted_chrome(&mut self, hosted: bool) {
        self.hosted_chrome = hosted;
    }

    fn metadata_chips(&self) -> Vec<MetadataChip> {
        let lang_badge = document::language_label(&self.nb.language);
        let lang_text = if let Some(ver) = &self.nb.language_version {
            format!("{lang_badge} {ver}")
        } else {
            lang_badge
        };
        let mut chips = vec![
            MetadataChip::tinted(self.nb.kernel_name.clone(), theme::BLUE),
            MetadataChip::tinted(lang_text, theme::ACCENT),
            MetadataChip::plain(format!("nbformat {}", self.nb.nbformat)),
            MetadataChip::plain(format!(
                "{} cells · {} code · {} md",
                self.nb.cells.len(),
                self.nb.code_count,
                self.nb.markdown_count
            )),
        ];
        if self.nb.raw_count > 0 {
            chips.push(MetadataChip::plain(format!("{} raw", self.nb.raw_count)));
        }
        if self.nb.truncated_cells > 0 {
            let noun = if self.nb.truncated_cells == 1 {
                "cell"
            } else {
                "cells"
            };
            chips.push(MetadataChip::tinted(
                format!("+{} {noun} omitted", self.nb.truncated_cells),
                chrome_kit::AMBER_TONE,
            ));
        }
        chips
    }

    fn truncation_notice(&self) -> Option<String> {
        if self.nb.truncated_cells == 0 {
            return None;
        }
        let noun = if self.nb.truncated_cells == 1 {
            "cell"
        } else {
            "cells"
        };
        Some(format!(
            "Showing the first {MAX_CELLS} cells ({} additional {noun} omitted from preview).",
            self.nb.truncated_cells
        ))
    }

    fn ui(&mut self, ui: &mut Ui, _actions: &mut Vec<ShellAction>) {
        let avail_w = {
            let w = ui.available_width();
            if w.is_finite() && w >= 1.0_f32 {
                w
            } else {
                240.0_f32
            }
        };
        let p = theme::palette(ui);
        let dark = ui.visuals().dark_mode;
        let match_count = self.match_indices.len();
        let safe = shell::hud_safe_zones(ui.ctx());

        let distinct_kinds = usize::from(self.nb.code_count > 0)
            + usize::from(self.nb.markdown_count > 0)
            + usize::from(self.nb.raw_count > 0);
        let show_standalone_match = !self.hosted_chrome && !self.search_query_lower.is_empty();
        let show_top_bar =
            distinct_kinds > 1 || self.nb.with_outputs_count > 0 || show_standalone_match;

        // ONE sleek 28px frameless hairline strip on wide panes (`>= 520px`), gracefully
        // wrapping onto tidy rows within `avail_w` on narrow embedded panes (e.g. Focus Drawer)
        // so the filter strip never forces its parent SidePanel wider.
        let mut filter_items: Vec<(CellFilter, String)> = Vec::with_capacity(4);
        let show_outputs_filter =
            self.nb.with_outputs_count > 0 && self.nb.with_outputs_count < self.nb.cells.len();
        if distinct_kinds > 1 || show_outputs_filter {
            filter_items.push((CellFilter::All, format!("All ({})", self.nb.cells.len())));
            if distinct_kinds > 1 && self.nb.code_count > 0 {
                filter_items.push((CellFilter::Code, format!("Code ({})", self.nb.code_count)));
            }
            if distinct_kinds > 1 && self.nb.markdown_count > 0 {
                filter_items.push((
                    CellFilter::Markdown,
                    format!("Markdown ({})", self.nb.markdown_count),
                ));
            }
            if show_outputs_filter {
                filter_items.push((
                    CellFilter::WithOutputs,
                    format!("Outputs ({})", self.nb.with_outputs_count),
                ));
            }
        }
        let place_collapse_inline = self.hosted_chrome || safe.top_right_inset > 0.0_f32;
        let toggle_text = if self.outputs_expanded {
            "Collapse outputs"
        } else {
            "Expand outputs"
        };
        let standalone_match_label = if show_standalone_match && safe.top_right_inset <= 0.0_f32 {
            Some(if match_count > 0 {
                format!(
                    "match {}/{match_count}",
                    self.active_match.min(match_count - 1) + 1
                )
            } else {
                "0 matches".to_owned()
            })
        } else {
            None
        };
        let mut next_filter: Option<CellFilter> = None;
        let mut toggled_all_outputs_left = false;
        let mut toggled_all_outputs_right = false;
        if show_top_bar {
            let mut left_w = 0.0_f32;
            for (idx, (_, label)) in filter_items.iter().enumerate() {
                if idx > 0 {
                    left_w += 4.0_f32;
                }
                left_w += measure_compact_seg_button_w(ui, label);
            }
            if self.nb.with_outputs_count > 0 && place_collapse_inline {
                if !filter_items.is_empty() {
                    left_w += 4.0_f32 + 1.0_f32 + 4.0_f32;
                }
                left_w += measure_compact_seg_button_w(ui, toggle_text);
            }
            let mut right_w = 0.0_f32;
            if self.nb.with_outputs_count > 0 && !place_collapse_inline {
                right_w += measure_compact_seg_button_w(ui, toggle_text);
            }
            if let Some(ref label) = standalone_match_label {
                if right_w > 0.0_f32 {
                    right_w += 4.0_f32;
                }
                right_w += measure_neutral_pill_w(ui, label);
            }
            let sides_gap = if left_w > 0.0_f32 && right_w > 0.0_f32 {
                8.0_f32
            } else {
                0.0_f32
            };
            let single_row_w = left_w + sides_gap + right_w;
            let fits_single_row = single_row_w + 12.0_f32 <= avail_w;

            ui.allocate_ui_with_layout(
                egui::vec2(avail_w, 0.0_f32),
                egui::Layout::top_down(Align::Min),
                |ui| {
                    ui.set_max_width(avail_w);
                    ui.spacing_mut().item_spacing.y = 0.0_f32;
                    ui.add_space(2.0_f32);
                    if fits_single_row {
                        ui.scope(|ui| {
                            ui.spacing_mut().interact_size.y = 22.0_f32;
                            ui.spacing_mut().item_spacing.x = 4.0_f32;
                            egui::Sides::new()
                                .shrink_left()
                                .height(24.0_f32)
                                .spacing(8.0_f32)
                                .show(
                                    ui,
                                    |ui| {
                                        for (kind, label) in &filter_items {
                                            let active = self.filter == *kind;
                                            if compact_seg_button(ui, label, active, p).clicked() {
                                                next_filter = Some(*kind);
                                            }
                                        }
                                        if self.nb.with_outputs_count > 0 && place_collapse_inline {
                                            if !filter_items.is_empty() {
                                                design::divider_v(ui, 14.0_f32);
                                            }
                                            if compact_seg_button(
                                                ui,
                                                toggle_text,
                                                !self.outputs_expanded,
                                                p,
                                            )
                                            .on_hover_text(
                                                "Expand or collapse outputs for all code cells",
                                            )
                                            .clicked()
                                            {
                                                toggled_all_outputs_left = true;
                                            }
                                        }
                                    },
                                    |ui| {
                                        if self.nb.with_outputs_count > 0
                                            && !place_collapse_inline
                                            && compact_seg_button(
                                                ui,
                                                toggle_text,
                                                !self.outputs_expanded,
                                                p,
                                            )
                                            .on_hover_text(
                                                "Expand or collapse outputs for all code cells",
                                            )
                                            .clicked()
                                        {
                                            toggled_all_outputs_right = true;
                                        }
                                        if let Some(ref label) = standalone_match_label {
                                            if match_count == 0 {
                                                neutral_pill(ui, label, p);
                                            } else {
                                                tinted_pill(ui, label, p.amber, p);
                                            }
                                        }
                                    },
                                );
                        });
                        ui.add_space(1.0_f32);
                    } else {
                        ui.scope(|ui| {
                            ui.set_max_width(avail_w);
                            ui.spacing_mut().interact_size.y = 22.0_f32;
                            ui.spacing_mut().item_spacing = egui::vec2(4.0_f32, 3.0_f32);
                            ui.horizontal_wrapped(|ui| {
                                for (kind, label) in &filter_items {
                                    let active = self.filter == *kind;
                                    if compact_seg_button(ui, label, active, p).clicked() {
                                        next_filter = Some(*kind);
                                    }
                                }
                                if self.nb.with_outputs_count > 0
                                    && compact_seg_button(
                                        ui,
                                        toggle_text,
                                        !self.outputs_expanded,
                                        p,
                                    )
                                    .on_hover_text("Expand or collapse outputs for all code cells")
                                    .clicked()
                                {
                                    toggled_all_outputs_left = true;
                                }
                                if let Some(ref label) = standalone_match_label {
                                    if match_count == 0 {
                                        neutral_pill(ui, label, p);
                                    } else {
                                        tinted_pill(ui, label, p.amber, p);
                                    }
                                }
                            });
                        });
                        ui.add_space(3.0_f32);
                    }
                    design::divider_h(ui);
                },
            );
        }

        if let Some(f) = next_filter {
            self.set_filter(f);
        }
        if toggled_all_outputs_left || toggled_all_outputs_right {
            self.outputs_expanded = !self.outputs_expanded;
            self.cell_output_overrides.clear();
            self.reset_height_estimates();
        }

        if let Some(notice) = self.truncation_notice() {
            if !crate::desktop::renderers::shell::shell_truncation_banner_active(ui.ctx()) {
                ui.allocate_ui_with_layout(
                    egui::vec2(avail_w, 0.0_f32),
                    egui::Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_max_width(avail_w);
                        chrome_kit::amber_notice_banner(ui, &notice);
                    },
                );
                ui.add_space(4.0_f32);
            }
        }

        if self.visible_indices.is_empty() {
            ui.allocate_ui_with_layout(
                egui::vec2(avail_w, 0.0_f32),
                egui::Layout::top_down(Align::Min),
                |ui| {
                    ui.set_max_width(avail_w);
                    render_notebook_notice(
                        ui,
                        if self.nb.cells.is_empty() {
                            "EMPTY"
                        } else {
                            "FILTERED"
                        },
                        p.muted,
                        if self.nb.cells.is_empty() {
                            "Empty notebook"
                        } else {
                            "No cells match the active filter"
                        },
                        if self.nb.cells.is_empty() {
                            "This notebook contains no cells."
                        } else {
                            "Switch back to All or clear the search query to see every cell."
                        },
                    );
                },
            );
            return;
        }

        let avail_w_hint = avail_w.min(NOTEBOOK_MAX_W);
        let layout_key = (
            (avail_w_hint / 24.0_f32).round() as i32,
            self.wrap_code,
            self.outputs_expanded,
        );
        if layout_key != self.last_layout_key {
            self.last_layout_key = layout_key;
            self.reset_height_estimates();
        }

        self.output_galleys.sync_epoch(theme::galley_epoch(ui.ctx()));

        let active_match_cell = self.match_indices.get(self.active_match).copied();
        let search_query = self.search_query.clone();
        let q_lower = self.search_query_lower.clone();
        let query_rev = self.query_rev;
        let base_dir = self.base_dir.clone();
        let wrap = self.wrap_code;
        let lang = self.nb.language.clone();
        let outputs_expanded = self.outputs_expanded;
        let cell_output_overrides = &self.cell_output_overrides;
        let visible_indices = &self.visible_indices;
        let cells = &mut self.nb.cells;
        let cell_heights = &mut self.cell_heights;
        let expanded_long_streams = &mut self.expanded_long_streams;
        let raw_tex_outputs = &mut self.raw_tex_outputs;
        let output_galleys = &mut self.output_galleys;
        let image_textures = &mut self.image_textures;
        let mut pending_scroll = self.pending_scroll_to_cell.take();
        let mut toggle_output_cell: Option<usize> = None;

        egui::ScrollArea::vertical()
            .id_salt(("notebook-scroll", self.filter as u8, q_lower.as_str()))
            .max_width(avail_w)
            .auto_shrink([false, false])
            .show_viewport(ui, |ui, viewport| {
                let outer_rect = ui.available_rect_before_wrap();
                let avail = outer_rect.width().min(avail_w).max(1.0_f32);
                let col_w = avail.min(NOTEBOOK_MAX_W);
                let pad_x = ((avail - col_w) * 0.5_f32).max(0.0_f32);
                // Card Frame horizontal chrome: 14px inner margin + 1px stroke on each side (30px).
                let card_inner_w = (col_w - 30.0_f32).max(1.0_f32);
                // Calm editorial Markdown prose horizontal margin: 8px each side (16px).
                let md_calm_inner_w = (col_w - 16.0_f32).max(1.0_f32);
                let col_origin_y = outer_rect.top();
                let overscan = 450.0_f32;
                let vis_min_y = viewport.min.y - overscan;
                let vis_max_y = viewport.max.y + overscan;
                let col_rect = Rect::from_min_max(
                    egui::pos2(outer_rect.left() + pad_x, outer_rect.top()),
                    egui::pos2(
                        outer_rect.left() + pad_x + col_w,
                        outer_rect.bottom().max(outer_rect.top()),
                    ),
                );

                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(col_rect)
                        .layout(egui::Layout::top_down(Align::Min)),
                    |ui| {
                        ui.set_width(col_w);
                        for &cell_idx in visible_indices {
                            let est_h = cell_heights
                                .get(cell_idx)
                                .copied()
                                .unwrap_or(140.0_f32)
                                .max(36.0_f32);
                            let rel_y = ui.cursor().top() - col_origin_y;
                            let force_scroll = pending_scroll == Some(cell_idx);
                            let in_viewport = rel_y + est_h >= vis_min_y && rel_y <= vis_max_y;

                            if !in_viewport && !force_scroll {
                                ui.allocate_space(egui::vec2(col_w, est_h));
                                ui.add_space(8.0_f32);
                                continue;
                            }

                            let overridden = cell_output_overrides.contains(&cell_idx);
                            let output_open = if outputs_expanded {
                                !overridden
                            } else {
                                overridden
                            };
                            let cell = &mut cells[cell_idx];
                            let has_err = cell.has_error();
                            let is_active_match =
                                !q_lower.is_empty() && active_match_cell == Some(cell_idx);
                            let is_calm_md =
                                cell.kind == CellKind::Markdown && !is_active_match;
                            let accent = if is_active_match {
                                Some(p.amber)
                            } else {
                                match cell.kind {
                                    CellKind::Code if has_err => Some(p.ink(theme::CORAL)),
                                    CellKind::Code => Some(theme::BLUE),
                                    CellKind::Markdown => None,
                                    CellKind::Raw => None,
                                }
                            };
                            let border_stroke = if is_active_match {
                                Stroke::new(1.5_f32, p.amber)
                            } else {
                                Stroke::new(1.0_f32, p.border)
                            };
                            let inner_w = if is_calm_md {
                                md_calm_inner_w
                            } else {
                                card_inner_w
                            };

                            let frame = if is_calm_md {
                                egui::Frame::new()
                                    .fill(Color32::TRANSPARENT)
                                    .stroke(Stroke::NONE)
                                    .corner_radius(6)
                                    .inner_margin(egui::Margin::symmetric(8, 5))
                            } else {
                                egui::Frame::new()
                                    .fill(p.panel)
                                    .stroke(border_stroke)
                                    .corner_radius(8)
                                    .inner_margin(egui::Margin::symmetric(14, 11))
                            };

                            let card = frame.show(ui, |ui| {
                                ui.vertical(|ui| {
                                    ui.set_width(inner_w);
                                    match cell.kind {
                                        CellKind::Markdown => {
                                            if !q_lower.is_empty() {
                                                let idx_label = format!("#{}", cell.index);
                                                let cell_index = cell.index;
                                                render_header_strip(
                                                    ui,
                                                    inner_w,
                                                    240.0_f32,
                                                    22.0_f32,
                                                    |ui| {
                                                        tinted_pill(ui, "Match", p.amber, p);
                                                        neutral_pill(ui, &idx_label, p);
                                                    },
                                                    |ui| {
                                                        let copy_id = ui
                                                            .id()
                                                            .with(("nb-copy-md", cell_index));
                                                        copy_button_with_feedback(
                                                            ui,
                                                            copy_id,
                                                            "Copy",
                                                            &cell.source,
                                                            p,
                                                        )
                                                        .on_hover_text("Copy Markdown cell source");
                                                    },
                                                );
                                                ui.add_space(4.0_f32);
                                            }
                                            if cell.source.trim().is_empty()
                                                && cell.attachments.is_empty()
                                            {
                                                ui.add(
                                                    egui::Label::new(
                                                        design::italic(
                                                            "(Empty Markdown cell)",
                                                            theme::SMALL_TEXT,
                                                        )
                                                        .color(p.muted),
                                                    )
                                                    .wrap(),
                                                );
                                            } else {
                                                render_markdown_cell(
                                                    ui,
                                                    cell.index,
                                                    &cell.source,
                                                    &cell.attachment_refs,
                                                    &mut cell.attachments,
                                                    base_dir.as_deref(),
                                                    &search_query,
                                                    is_calm_md,
                                                    image_textures,
                                                    p,
                                                );
                                            }
                                        }
                                        CellKind::Code => {
                                            let exec_label = match cell.execution_count {
                                                Some(n) => format!("[In {n}]"),
                                                None => "[ ]".to_owned(),
                                            };
                                            let output_count = cell.outputs.len();
                                            let outputs_label = format!(
                                                "{output_count} {}",
                                                if output_count == 1 {
                                                    "output"
                                                } else {
                                                    "outputs"
                                                }
                                            );
                                            let has_exec = cell.execution_count.is_some();
                                            let cell_index = cell.index;
                                            let cell_lang = cell
                                                .language_override
                                                .as_deref()
                                                .unwrap_or(lang.as_str());
                                            let override_pill = cell
                                                .language_override
                                                .as_deref()
                                                .map(document::language_label);
                                            let code_header_stack_w = if q_lower.is_empty() {
                                                380.0_f32
                                            } else {
                                                440.0_f32
                                            };
                                            render_header_strip(
                                                ui,
                                                inner_w,
                                                code_header_stack_w,
                                                24.0_f32,
                                                |ui| {
                                                    if has_exec {
                                                        tinted_pill(
                                                            ui,
                                                            &exec_label,
                                                            theme::BLUE,
                                                            p,
                                                        );
                                                    } else {
                                                        neutral_pill(ui, &exec_label, p);
                                                    }
                                                    if let Some(ref ov_label) = override_pill {
                                                        tinted_pill(
                                                            ui,
                                                            ov_label,
                                                            p.accent,
                                                            p,
                                                        );
                                                    }
                                                    if has_err {
                                                        tinted_pill(
                                                            ui,
                                                            "ERROR",
                                                            theme::CORAL,
                                                            p,
                                                        );
                                                    } else if output_count > 0 {
                                                        neutral_pill(ui, &outputs_label, p);
                                                    }
                                                    if !q_lower.is_empty() {
                                                        tinted_pill(ui, "Match", p.amber, p);
                                                    }
                                                },
                                                |ui| {
                                                    let copy_id = ui
                                                        .id()
                                                        .with(("nb-copy-code", cell_index));
                                                    copy_button_with_feedback(
                                                        ui,
                                                        copy_id,
                                                        "Copy",
                                                        &cell.source,
                                                        p,
                                                    )
                                                    .on_hover_text("Copy code cell");
                                                    if output_count > 0 {
                                                        let lbl = if output_open {
                                                            "Hide output"
                                                        } else {
                                                            "Show output"
                                                        };
                                                        if ui
                                                            .add(
                                                                egui::Button::new(
                                                                    RichText::new(lbl).size(
                                                                        theme::SMALL_TEXT,
                                                                    ),
                                                                )
                                                                .small(),
                                                            )
                                                            .clicked()
                                                        {
                                                            toggle_output_cell = Some(cell_idx);
                                                        }
                                                    }
                                                },
                                            );
                                            ui.add_space(1.0_f32);
                                            design::divider_h(ui);
                                            ui.add_space(3.0_f32);
                                            // Framed code block with syntax highlighting & line numbers
                                            egui::Frame::new()
                                                .fill(p.field)
                                                .stroke(Stroke::new(1.0_f32, p.hairline))
                                                .corner_radius(6)
                                                .inner_margin(0)
                                                .show(ui, |ui| {
                                                    let code_w = ui
                                                        .available_width()
                                                        .min(inner_w)
                                                        .max(1.0_f32);
                                                    ui.vertical(|ui| {
                                                        ui.set_width(code_w);
                                                        if cell.source.is_empty() {
                                                            egui::Frame::NONE
                                                                .inner_margin(
                                                                    egui::Margin::symmetric(10, 8),
                                                                )
                                                                .show(ui, |ui| {
                                                                    ui.add(
                                                                        egui::Label::new(
                                                                            design::italic(
                                                                                "(Empty code cell)",
                                                                                theme::SMALL_TEXT,
                                                                            )
                                                                            .color(p.muted),
                                                                        )
                                                                        .wrap(),
                                                                    );
                                                                });
                                                        } else if wrap && code_w >= 200.0_f32 {
                                                            document::code_view(
                                                                ui,
                                                                &cell.source,
                                                                cell_lang,
                                                                true,
                                                                1,
                                                            );
                                                        } else {
                                                            egui::ScrollArea::horizontal()
                                                                .id_salt(("nb-code", cell.index))
                                                                .max_width(code_w)
                                                                .auto_shrink([false, true])
                                                                .show(ui, |ui| {
                                                                    document::code_view(
                                                                        ui,
                                                                        &cell.source,
                                                                        cell_lang,
                                                                        wrap,
                                                                        1,
                                                                    );
                                                                });
                                                        }
                                                    });
                                                });

                                            // Cell outputs
                                            if !cell.outputs.is_empty() && output_open {
                                                ui.add_space(8.0_f32);
                                                for (out_idx, output) in
                                                    cell.outputs.iter_mut().enumerate()
                                                {
                                                    if out_idx > 0 {
                                                        ui.add_space(6.0_f32);
                                                    }
                                                    render_cell_output(
                                                        ui,
                                                        cell_idx,
                                                        cell.index,
                                                        out_idx,
                                                        output,
                                                        &search_query,
                                                        &q_lower,
                                                        query_rev,
                                                        base_dir.as_deref(),
                                                        wrap,
                                                        expanded_long_streams,
                                                        raw_tex_outputs,
                                                        output_galleys,
                                                        image_textures,
                                                        p,
                                                        dark,
                                                    );
                                                }
                                            }
                                        }
                                        CellKind::Raw => {
                                            let idx_label = format!("#{}", cell.index);
                                            let cell_index = cell.index;
                                            render_header_strip(
                                                ui,
                                                inner_w,
                                                240.0_f32,
                                                24.0_f32,
                                                |ui| {
                                                    neutral_pill(ui, "RAW", p);
                                                    neutral_pill(ui, &idx_label, p);
                                                    if !q_lower.is_empty() {
                                                        tinted_pill(ui, "Match", p.amber, p);
                                                    }
                                                },
                                                |ui| {
                                                    let copy_id = ui
                                                        .id()
                                                        .with(("nb-copy-raw", cell_index));
                                                    copy_button_with_feedback(
                                                        ui,
                                                        copy_id,
                                                        "Copy",
                                                        &cell.source,
                                                        p,
                                                    )
                                                    .on_hover_text("Copy raw cell");
                                                },
                                            );
                                            ui.add_space(1.0_f32);
                                            design::divider_h(ui);
                                            ui.add_space(3.0_f32);
                                            egui::Frame::new()
                                                .fill(p.field)
                                                .stroke(Stroke::new(1.0_f32, p.hairline))
                                                .corner_radius(6)
                                                .inner_margin(egui::Margin::symmetric(10, 8))
                                                .show(ui, |ui| {
                                                    let raw_w =
                                                        ui.available_width().max(1.0_f32);
                                                    ui.vertical(|ui| {
                                                        ui.set_width(raw_w);
                                                        ui.add(
                                                            egui::Label::new(
                                                                RichText::new(&cell.source)
                                                                    .monospace()
                                                                    .size(13.0_f32)
                                                                    .color(p.text),
                                                            )
                                                            .wrap()
                                                            .selectable(true),
                                                        );
                                                    });
                                                });
                                        }
                                    }
                                });
                            });
                            let card_rect = card.response.rect;
                            if let Some(slot) = cell_heights.get_mut(cell_idx) {
                                *slot = card_rect.height().max(36.0_f32);
                            }
                            if force_scroll {
                                card.response.scroll_to_me(Some(Align::Center));
                                pending_scroll = None;
                            }
                            if is_calm_md {
                                // Subtle zero-jitter hover-reveal `#N` / `Copy` overlay on calm Markdown cells.
                                if q_lower.is_empty()
                                    && card_rect.width() >= 110.0_f32
                                    && card_rect.height() >= 22.0_f32
                                    && ui.rect_contains_pointer(card_rect)
                                {
                                    ui.painter().rect_stroke(
                                        card_rect,
                                        6.0_f32,
                                        Stroke::new(
                                            0.75_f32,
                                            p.hairline.gamma_multiply(0.85_f32),
                                        ),
                                        egui::StrokeKind::Inside,
                                    );
                                    let overlay_rect = Rect::from_min_max(
                                        egui::pos2(
                                            (card_rect.right() - 160.0_f32)
                                                .max(card_rect.left() + 4.0_f32),
                                            card_rect.top() + 2.0_f32,
                                        ),
                                        egui::pos2(
                                            card_rect.right() - 4.0_f32,
                                            (card_rect.top() + 28.0_f32).min(card_rect.bottom()),
                                        ),
                                    );
                                    let idx_label = format!("#{}", cell.index);
                                    let cell_index = cell.index;
                                    let mut overlay_ui = ui.new_child(
                                        egui::UiBuilder::new()
                                            .max_rect(overlay_rect)
                                            .layout(egui::Layout::right_to_left(Align::Min)),
                                    );
                                    egui::Frame::new()
                                        .fill(p.panel.gamma_multiply(0.94_f32))
                                        .stroke(Stroke::new(0.75_f32, p.hairline))
                                        .corner_radius(5)
                                        .inner_margin(egui::Margin::symmetric(5, 2))
                                        .show(&mut overlay_ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 5.0_f32;
                                                ui.label(
                                                    RichText::new(&idx_label)
                                                        .monospace()
                                                        .size(10.5_f32)
                                                        .color(p.muted),
                                                );
                                                let copy_id = ui
                                                    .id()
                                                    .with(("nb-copy-md-hover", cell_index));
                                                copy_button_with_feedback(
                                                    ui,
                                                    copy_id,
                                                    "Copy",
                                                    &cell.source,
                                                    p,
                                                )
                                                .on_hover_text("Copy Markdown cell source");
                                            });
                                        });
                                }
                            } else {
                                design::specimen_card_chrome(
                                    ui.painter(),
                                    card_rect,
                                    8.0_f32,
                                    accent,
                                    p,
                                    dark,
                                );
                            }
                            ui.add_space(8.0_f32);
                        }
                        ui.add_space(6.0_f32);
                    },
                );
            });

        if pending_scroll.is_some() {
            self.pending_scroll_to_cell = pending_scroll;
        }
        if let Some(cell_idx) = toggle_output_cell {
            self.toggle_cell_output(cell_idx);
        }
    }
}

fn render_notebook_image(
    ui: &mut Ui,
    tex_name: String,
    img: &mut NotebookImage,
    tex_cache: &mut NotebookTextureLru,
    max_w_avail: f32,
    alt_caption: Option<&str>,
    p: theme::Palette,
) {
    let tex_opt = if let Some(cached) = tex_cache.get(&tex_name) {
        Some(cached)
    } else if img.error.is_none() {
        img.decode_pixels().map(|pixels| {
            let bytes = pixels
                .size[0]
                .saturating_mul(pixels.size[1])
                .saturating_mul(4);
            let handle =
                ui.ctx()
                    .load_texture(tex_name.clone(), pixels, egui::TextureOptions::LINEAR);
            tex_cache.insert(tex_name, handle.clone(), bytes);
            handle
        })
    } else {
        None
    };
    if let Some(tex) = &tex_opt {
        let nat = tex.size_vec2();
        let max_w = (max_w_avail - 20.0_f32).clamp(1.0_f32, 840.0_f32);
        let max_h = 560.0_f32;
        let scale = (max_w / nat.x.max(1.0_f32))
            .min(max_h / nat.y.max(1.0_f32))
            .min(1.0_f32);
        let size = nat * scale;
        // Light paper backing only for transparent rasters or SVGs; opaque plots use `p.field`.
        let backing = if img.needs_paper_backing {
            Color32::from_rgb(252, 251, 248)
        } else {
            p.field
        };
        ui.vertical_centered(|ui| {
            egui::Frame::new()
                .fill(backing)
                .stroke(Stroke::new(1.0_f32, p.border))
                .corner_radius(6)
                .inner_margin(egui::Margin::same(8))
                .show(ui, |ui| {
                    let mut widget = egui::Image::new(tex)
                        .fit_to_exact_size(size)
                        .corner_radius(4.0_f32);
                    if let Some(alt) = alt_caption.filter(|s| !s.trim().is_empty()) {
                        widget = widget.alt_text(alt);
                    }
                    ui.add(widget);
                });
            ui.add_space(2.0_f32);
            let meta = if let Some(alt) = alt_caption.filter(|s| !s.trim().is_empty()) {
                format!(
                    "{alt} · {} × {} px · {}",
                    img.orig_w, img.orig_h, img.format_label
                )
            } else {
                format!("{} × {} px · {}", img.orig_w, img.orig_h, img.format_label)
            };
            ui.add(
                egui::Label::new(
                    RichText::new(meta)
                        .monospace()
                        .size(11.0_f32)
                        .color(p.muted),
                )
                .wrap(),
            );
        });
        ui.add_space(4.0_f32);
    } else if let Some(err) = &img.error {
        let coral = p.ink(theme::CORAL);
        egui::Frame::new()
            .fill(p.field)
            .stroke(Stroke::new(1.0_f32, coral.gamma_multiply(0.5)))
            .corner_radius(5)
            .inner_margin(egui::Margin::symmetric(9, 6))
            .show(ui, |ui| {
                let w = ui.available_width().max(1.0_f32);
                ui.vertical(|ui| {
                    ui.set_width(w);
                    ui.horizontal_wrapped(|ui| {
                        tinted_pill(ui, img.format_label, theme::CORAL, p);
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("Could not decode inline image: {err}"))
                                    .size(theme::SMALL_TEXT)
                                    .color(p.muted),
                            )
                            .wrap(),
                        );
                    });
                });
            });
        ui.add_space(4.0_f32);
    }
}

#[allow(clippy::too_many_arguments)]
fn render_markdown_cell(
    ui: &mut Ui,
    cell_index: usize,
    source: &str,
    attachment_refs: &[AttachmentRef],
    attachments: &mut [NotebookAttachment],
    base_dir: Option<&Path>,
    search_query: &str,
    is_calm_md: bool,
    image_textures: &mut NotebookTextureLru,
    p: theme::Palette,
) {
    let dark = ui.visuals().dark_mode;
    let md_opts = document::MarkdownViewOptions {
        find_query: search_query,
        inline_code_bg: (is_calm_md && dark).then_some(p.header),
        ..Default::default()
    };
    if attachments.is_empty() {
        let _ = document::markdown_document(ui, source, base_dir, md_opts);
        return;
    }

    let mut rendered = vec![false; attachments.len()];
    let mut cursor = 0_usize;
    let avail_w = ui.available_width().max(1.0_f32);

    for att_ref in attachment_refs {
        let att_idx = att_ref.attachment_idx;
        if att_idx >= attachments.len() {
            continue;
        }
        if att_ref.start > cursor {
            let before = &source[cursor..att_ref.start];
            if !before.trim().is_empty() {
                let _ = document::markdown_document(ui, before, base_dir, md_opts);
                ui.add_space(4.0_f32);
            }
        }
        let att = &mut attachments[att_idx];
        let caption = if att_ref.alt.trim().is_empty() {
            Some(att.name.as_str())
        } else {
            Some(att_ref.alt.as_str())
        };
        render_notebook_image(
            ui,
            format!("nb-att-{cell_index}-{att_idx}"),
            &mut att.image,
            image_textures,
            avail_w,
            caption,
            p,
        );
        rendered[att_idx] = true;
        cursor = att_ref.end;
    }

    if cursor < source.len() {
        let tail = &source[cursor..];
        if !tail.trim().is_empty() {
            let _ = document::markdown_document(ui, tail, base_dir, md_opts);
        }
    }

    for (att_idx, att) in attachments.iter_mut().enumerate() {
        if !rendered[att_idx] {
            ui.add_space(4.0_f32);
            let name = att.name.clone();
            render_notebook_image(
                ui,
                format!("nb-att-{cell_index}-{att_idx}"),
                &mut att.image,
                image_textures,
                avail_w,
                Some(name.as_str()),
                p,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_cell_output(
    ui: &mut Ui,
    cell_idx: usize,
    cell_index: usize,
    out_idx: usize,
    output: &mut CellOutput,
    search_query: &str,
    q_lower: &str,
    query_rev: u64,
    base_dir: Option<&Path>,
    wrap_code: bool,
    expanded_streams: &mut HashSet<(usize, usize)>,
    raw_tex_outputs: &mut HashSet<(usize, usize)>,
    output_galleys: &mut OutputGalleyCache,
    image_textures: &mut NotebookTextureLru,
    p: theme::Palette,
    dark: bool,
) {
    let coral = p.ink(theme::CORAL);
    match output {
        CellOutput::Stream {
            kind,
            text,
            styled_lines,
        } => {
            let is_err = *kind == StreamKind::Stderr;
            let fill = if is_err {
                p.field.lerp_to_gamma(coral, if dark { 0.14 } else { 0.08 })
            } else {
                p.plinth
            };
            let stroke = if is_err {
                coral.gamma_multiply(0.48)
            } else {
                p.hairline
            };
            let trimmed = text.trim_end_matches('\n');
            let effective_lines = trim_trailing_empty_ansi_lines(styled_lines);
            let line_count = effective_lines.len().max(1);
            let key = (cell_index, out_idx);
            let is_long = line_count > STREAM_COLLAPSE_LINES;
            let expanded = !is_long || expanded_streams.contains(&key);

            egui::Frame::new()
                .fill(fill)
                .stroke(Stroke::new(1.0_f32, stroke))
                .corner_radius(5)
                .inner_margin(egui::Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    let out_w = ui.available_width().max(1.0_f32);
                    ui.vertical(|ui| {
                        ui.set_width(out_w);
                        render_header_strip(
                            ui,
                            out_w,
                            240.0_f32,
                            22.0_f32,
                            |ui| {
                                if is_err {
                                    tinted_pill(ui, "STDERR", theme::CORAL, p);
                                } else {
                                    neutral_pill(ui, "STDOUT", p);
                                }
                                if is_long {
                                    ui.label(
                                        RichText::new(format!("{line_count} lines"))
                                            .monospace()
                                            .size(11.0_f32)
                                            .color(p.muted),
                                    );
                                }
                            },
                            |ui| {
                                let copy_id =
                                    ui.id().with(("nb-copy-stream", cell_index, out_idx));
                                copy_button_with_feedback(ui, copy_id, "Copy", trimmed, p)
                                    .on_hover_text("Copy stream output");
                            },
                        );
                        design::divider_h(ui);
                        ui.add_space(1.0_f32);
                        let fg = if is_err {
                            p.ink_on(coral.lerp_to_gamma(p.text, 0.35), fill)
                        } else {
                            p.ink_on(p.text, fill)
                        };
                        let shown_lines = if expanded {
                            effective_lines
                        } else {
                            &effective_lines[..STREAM_COLLAPSE_LINES.min(effective_lines.len())]
                        };
                        let stream_galley = output_galleys.get_or_insert_with(
                            OutputGalleyKey {
                                cell_idx,
                                out_idx,
                                slot: 0,
                                dark,
                                query_rev,
                                raw_tex: expanded,
                                width_bucket: 0,
                            },
                            || {
                                let job = build_ansi_layout_job(
                                    shown_lines,
                                    12.5_f32,
                                    fg,
                                    fill,
                                    q_lower,
                                    p,
                                    dark,
                                );
                                ui.fonts_mut(|f| f.layout_job(job))
                            },
                        );
                        egui::ScrollArea::horizontal()
                            .id_salt(("nb-stream", cell_index, out_idx))
                            .max_width(out_w)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.add(egui::Label::new(stream_galley).selectable(true));
                            });
                        if is_long {
                            ui.add_space(4.0_f32);
                            let lbl = if expanded {
                                "Collapse output".to_owned()
                            } else {
                                format!(
                                    "Show all {line_count} lines (+{} hidden)",
                                    line_count - STREAM_COLLAPSE_LINES
                                )
                            };
                            if ui.small_button(lbl).clicked() {
                                if expanded {
                                    expanded_streams.remove(&key);
                                } else {
                                    expanded_streams.insert(key);
                                }
                            }
                        }
                    });
                });
        }
        CellOutput::Error {
            ename,
            evalue,
            traceback,
            plain_traceback,
            styled_traceback,
        } => {
            let fill = p.panel.lerp_to_gamma(coral, if dark { 0.13 } else { 0.07 });
            let stroke = coral.gamma_multiply(if dark { 0.55 } else { 0.50 });
            let card = egui::Frame::new()
                .fill(fill)
                .stroke(Stroke::new(1.0_f32, stroke))
                .corner_radius(CornerRadius {
                    nw: 2,
                    sw: 2,
                    ne: 6,
                    se: 6,
                })
                .inner_margin(egui::Margin {
                    left: 14,
                    right: 11,
                    top: 8,
                    bottom: 8,
                })
                .show(ui, |ui| {
                    let err_w = ui.available_width().max(1.0_f32);
                    ui.vertical(|ui| {
                        ui.set_width(err_w);
                        let headline = if evalue.is_empty() {
                            ename.clone()
                        } else {
                            format!("{ename}: {evalue}")
                        };
                        let tb_copy = if traceback.is_empty() {
                            headline.as_str()
                        } else {
                            plain_traceback.as_str()
                        };
                        render_header_strip(
                            ui,
                            err_w,
                            260.0_f32,
                            24.0_f32,
                            |ui| {
                                tinted_pill(ui, "TRACEBACK", theme::CORAL, p);
                            },
                            |ui| {
                                let copy_id =
                                    ui.id().with(("nb-copy-err", cell_index, out_idx));
                                copy_button_with_feedback(
                                    ui,
                                    copy_id,
                                    "Copy traceback",
                                    tb_copy,
                                    p,
                                )
                                .on_hover_text("Copy ANSI-stripped traceback");
                            },
                        );
                        design::divider_h(ui);
                        ui.add_space(2.0_f32);
                        ui.add(
                            egui::Label::new(
                                design::mono_bold(&headline, 13.5_f32)
                                    .color(p.ink_on(theme::CORAL, fill)),
                            )
                            .wrap()
                            .selectable(true),
                        );
                        if !traceback.is_empty() {
                            ui.add_space(4.0_f32);
                            egui::CollapsingHeader::new(
                                RichText::new(format!("Traceback ({} lines)", traceback.len()))
                                    .size(theme::SMALL_TEXT)
                                    .color(p.ink_on(p.text, fill)),
                            )
                            .id_salt(("nb-tb", cell_index, out_idx))
                            .default_open(traceback.len() <= 14)
                            .show(ui, |ui| {
                                egui::Frame::new()
                                    .fill(p.plinth)
                                    .stroke(Stroke::new(0.75_f32, p.hairline))
                                    .corner_radius(5)
                                    .inner_margin(egui::Margin::symmetric(9, 7))
                                    .show(ui, |ui| {
                                        let tb_w = ui.available_width().max(1.0_f32);
                                        ui.vertical(|ui| {
                                            ui.set_width(tb_w);
                                            egui::ScrollArea::horizontal()
                                                .id_salt(("nb-tb-scroll", cell_index, out_idx))
                                                .max_width(tb_w)
                                                .auto_shrink([false, true])
                                                .show(ui, |ui| {
                                                    let tb_galley = output_galleys
                                                        .get_or_insert_with(
                                                            OutputGalleyKey {
                                                                cell_idx,
                                                                out_idx,
                                                                slot: 1,
                                                                dark,
                                                                query_rev,
                                                                raw_tex: false,
                                                                width_bucket: 0,
                                                            },
                                                            || {
                                                                let tb_job = build_ansi_layout_job(
                                                                    styled_traceback,
                                                                    12.0_f32,
                                                                    p.ink_on(p.text, p.plinth),
                                                                    p.plinth,
                                                                    q_lower,
                                                                    p,
                                                                    dark,
                                                                );
                                                                ui.fonts_mut(|f| {
                                                                    f.layout_job(tb_job)
                                                                })
                                                            },
                                                        );
                                                    ui.add(
                                                        egui::Label::new(tb_galley)
                                                            .selectable(true),
                                                    );
                                                });
                                        });
                                    });
                            });
                        }
                    });
                });
            let r = card.response.rect;
            let rail = Rect::from_min_max(
                r.min,
                egui::pos2((r.left() + 3.0_f32).min(r.right()), r.bottom()),
            );
            ui.painter()
                .rect_filled(rail, CornerRadius::same(2), coral);
        }
        CellOutput::Display(display) => {
            let super::parse::DisplayOutput {
                execution_count,
                images,
                markdown,
                latex,
                latex_unicode,
                html,
                json,
                plain,
                styled_plain,
            } = display.as_mut();
            let disp_w = ui.available_width().max(1.0_f32);
            ui.vertical(|ui| {
                ui.set_width(disp_w);
                if let Some(n) = execution_count {
                    ui.horizontal(|ui| {
                        tinted_pill(ui, &format!("[Out {n}]"), theme::GREEN, p);
                    });
                    ui.add_space(4.0_f32);
                }

                let mut rendered_rich = false;

                // 1. Cached inline image (single best MIME: SVG -> PNG -> WebP -> JPEG -> GIF)
                for (img_idx, img) in images.iter_mut().enumerate() {
                    rendered_rich = true;
                    render_notebook_image(
                        ui,
                        format!("nb-img-{cell_index}-{out_idx}-{img_idx}"),
                        img,
                        image_textures,
                        disp_w,
                        None,
                        p,
                    );
                }

                // 2. Markdown rich display
                if !rendered_rich {
                    if let Some(md) = markdown {
                        rendered_rich = true;
                        egui::Frame::new()
                            .fill(p.field)
                            .stroke(Stroke::new(1.0_f32, p.hairline))
                            .corner_radius(6)
                            .inner_margin(egui::Margin::symmetric(12, 9))
                            .show(ui, |ui| {
                                let md_w = ui.available_width().max(1.0_f32);
                                ui.vertical(|ui| {
                                    ui.set_width(md_w);
                                    let _ = document::markdown_document(
                                        ui,
                                        md,
                                        base_dir,
                                        document::MarkdownViewOptions {
                                            find_query: search_query,
                                            ..Default::default()
                                        },
                                    );
                                });
                            });
                        ui.add_space(4.0_f32);
                    }
                }

                // 3. Passive HTML rich display (DataFrames, tables, formatted HTML outputs)
                if let Some(html_out) = html.as_ref() {
                    if !rendered_rich {
                        rendered_rich = true;
                        egui::Frame::new()
                            .fill(p.field)
                            .stroke(Stroke::new(1.0_f32, p.hairline))
                            .corner_radius(6)
                            .inner_margin(egui::Margin::symmetric(11, 8))
                            .show(ui, |ui| {
                                let html_w = ui.available_width().max(1.0_f32);
                                ui.vertical(|ui| {
                                    ui.set_width(html_w);
                                    render_header_strip(
                                        ui,
                                        html_w,
                                        240.0_f32,
                                        22.0_f32,
                                        |ui| {
                                            neutral_pill(ui, "HTML OUTPUT", p);
                                        },
                                        |ui| {
                                            let copy_id = ui.id().with((
                                                "nb-copy-html",
                                                cell_index,
                                                out_idx,
                                            ));
                                            copy_button_with_feedback(
                                                ui,
                                                copy_id,
                                                "Copy text",
                                                &html_out.plain_text,
                                                p,
                                            )
                                            .on_hover_text("Copy extracted output text");
                                        },
                                    );
                                    design::divider_h(ui);
                                    ui.add_space(1.0_f32);
                                    html_out.fragment.show(
                                        ui,
                                        q_lower,
                                        cell_index.wrapping_mul(31) ^ out_idx,
                                    );
                                });
                            });
                        ui.add_space(4.0_f32);
                    }
                }

                // 4. LaTeX math rich display (`text/latex`) with Unicode math typesetting + TeX toggle
                if !rendered_rich {
                    if let Some(tex) = latex {
                        rendered_rich = true;
                        let tex_key = (cell_idx, out_idx);
                        let mut show_raw_tex = raw_tex_outputs.contains(&tex_key);
                        let rail_tone = p.ink(p.blue);
                        let math_bg =
                            p.field
                                .lerp_to_gamma(rail_tone, if dark { 0.11 } else { 0.06 });
                        let math_fg = p.ink_on(p.text, math_bg);
                        let plate = egui::Frame::new()
                            .fill(math_bg)
                            .stroke(Stroke::new(1.0_f32, rail_tone.gamma_multiply(0.32_f32)))
                            .corner_radius(CornerRadius {
                                nw: 2,
                                sw: 2,
                                ne: 6,
                                se: 6,
                            })
                            .inner_margin(egui::Margin {
                                left: 14,
                                right: 11,
                                top: 8,
                                bottom: 8,
                            })
                            .show(ui, |ui| {
                                let tex_w = ui.available_width().max(1.0_f32);
                                ui.vertical(|ui| {
                                    ui.set_width(tex_w);
                                    let mut toggle_raw = false;
                                    render_header_strip(
                                        ui,
                                        tex_w,
                                        260.0_f32,
                                        22.0_f32,
                                        |ui| {
                                            tinted_pill(
                                                ui,
                                                if show_raw_tex { "TEX" } else { "MATH" },
                                                theme::BLUE,
                                                p,
                                            );
                                        },
                                        |ui| {
                                            let copy_id = ui
                                                .id()
                                                .with(("nb-copy-tex", cell_index, out_idx));
                                            copy_button_with_feedback(
                                                ui,
                                                copy_id,
                                                "Copy TeX",
                                                tex.trim(),
                                                p,
                                            )
                                            .on_hover_text("Copy raw LaTeX expression");
                                            if compact_seg_button(ui, "TeX", show_raw_tex, p)
                                                .on_hover_text(
                                                    "Toggle between Unicode math and raw LaTeX",
                                                )
                                                .clicked()
                                            {
                                                toggle_raw = true;
                                            }
                                        },
                                    );
                                    if toggle_raw {
                                        show_raw_tex = !show_raw_tex;
                                        if show_raw_tex {
                                            raw_tex_outputs.insert(tex_key);
                                        } else {
                                            raw_tex_outputs.remove(&tex_key);
                                        }
                                    }
                                    ui.add_space(2.0_f32);
                                    let width_bucket = (tex_w / 8.0_f32)
                                        .floor()
                                        .clamp(1.0_f32, u16::MAX as f32)
                                        as u16;
                                    let wrap_w = ((width_bucket as f32) * 8.0_f32)
                                        .min(tex_w)
                                        .max(1.0_f32);
                                    let math_galley = output_galleys.get_or_insert_with(
                                        OutputGalleyKey {
                                            cell_idx,
                                            out_idx,
                                            slot: 2,
                                            dark,
                                            query_rev,
                                            raw_tex: show_raw_tex,
                                            width_bucket,
                                        },
                                        || {
                                            let mut job = egui::text::LayoutJob::default();
                                            job.wrap.max_width = wrap_w;
                                            let (display_str, base_fmt) = if show_raw_tex {
                                                (
                                                    strip_outer_tex_delimiters(tex),
                                                    egui::TextFormat {
                                                        font_id: FontId::monospace(13.5_f32),
                                                        line_height: Some(20.0_f32),
                                                        color: math_fg,
                                                        ..Default::default()
                                                    },
                                                )
                                            } else {
                                                (
                                                    latex_unicode.as_deref().unwrap_or_else(|| {
                                                        strip_outer_tex_delimiters(tex)
                                                    }),
                                                    egui::TextFormat {
                                                        font_id: FontId::proportional(15.5_f32),
                                                        line_height: Some(22.5_f32),
                                                        color: math_fg,
                                                        ..Default::default()
                                                    },
                                                )
                                            };
                                            append_ansi_span_with_query(
                                                &mut job,
                                                display_str,
                                                base_fmt,
                                                q_lower,
                                                p,
                                                dark,
                                            );
                                            ui.fonts_mut(|f| f.layout_job(job))
                                        },
                                    );
                                    ui.add(egui::Label::new(math_galley).selectable(true));
                                });
                            });
                        let r = plate.response.rect;
                        let rail = Rect::from_min_max(
                            r.min,
                            egui::pos2((r.left() + 3.0_f32).min(r.right()), r.bottom()),
                        );
                        ui.painter().rect_filled(
                            rail,
                            CornerRadius::same(2),
                            rail_tone.gamma_multiply(0.75_f32),
                        );
                        ui.add_space(4.0_f32);
                    }
                }

                // 5. Syntax-highlighted JSON output (`application/json`)
                if !rendered_rich {
                    if let Some(json_str) = json {
                        rendered_rich = true;
                        egui::Frame::new()
                            .fill(p.field)
                            .stroke(Stroke::new(1.0_f32, p.hairline))
                            .corner_radius(6)
                            .inner_margin(0)
                            .show(ui, |ui| {
                                let json_w = ui.available_width().max(1.0_f32);
                                ui.vertical(|ui| {
                                    ui.set_width(json_w);
                                    egui::Frame::NONE
                                        .inner_margin(egui::Margin::symmetric(10, 4))
                                        .show(ui, |ui| {
                                            render_header_strip(
                                                ui,
                                                (json_w - 20.0_f32).max(1.0_f32),
                                                220.0_f32,
                                                22.0_f32,
                                                |ui| {
                                                    tinted_pill(ui, "JSON", p.accent, p);
                                                },
                                                |ui| {
                                                    let copy_id = ui.id().with((
                                                        "nb-copy-json",
                                                        cell_index,
                                                        out_idx,
                                                    ));
                                                    copy_button_with_feedback(
                                                        ui,
                                                        copy_id,
                                                        "Copy JSON",
                                                        json_str,
                                                        p,
                                                    )
                                                    .on_hover_text("Copy formatted JSON output");
                                                },
                                            );
                                        });
                                    design::divider_h(ui);
                                    if wrap_code && json_w >= 200.0_f32 {
                                        document::code_view(ui, json_str, "json", true, 1);
                                    } else {
                                        egui::ScrollArea::horizontal()
                                            .id_salt(("nb-json", cell_index, out_idx))
                                            .max_width(json_w)
                                            .auto_shrink([false, true])
                                            .show(ui, |ui| {
                                                document::code_view(
                                                    ui, json_str, "json", wrap_code, 1,
                                                );
                                            });
                                    }
                                });
                            });
                        ui.add_space(4.0_f32);
                    }
                }

                // 6. Plain text fallback (ANSI-colored, or collapsible alt text when richer display rendered)
                if let Some(text) = plain {
                    let trimmed = text.trim_end_matches('\n');
                    let effective_lines = trim_trailing_empty_ansi_lines(styled_plain);
                    if !rendered_rich {
                        egui::Frame::new()
                            .fill(p.plinth)
                            .stroke(Stroke::new(1.0_f32, p.hairline))
                            .corner_radius(5)
                            .inner_margin(egui::Margin::symmetric(10, 7))
                            .show(ui, |ui| {
                                let plain_w = ui.available_width().max(1.0_f32);
                                ui.vertical(|ui| {
                                    ui.set_width(plain_w);
                                    let plain_galley = output_galleys.get_or_insert_with(
                                        OutputGalleyKey {
                                            cell_idx,
                                            out_idx,
                                            slot: 3,
                                            dark,
                                            query_rev,
                                            raw_tex: false,
                                            width_bucket: 0,
                                        },
                                        || {
                                            let job = build_ansi_layout_job(
                                                effective_lines,
                                                12.5_f32,
                                                p.ink_on(p.text, p.plinth),
                                                p.plinth,
                                                q_lower,
                                                p,
                                                dark,
                                            );
                                            ui.fonts_mut(|f| f.layout_job(job))
                                        },
                                    );
                                    egui::ScrollArea::horizontal()
                                        .id_salt(("nb-plain", cell_index, out_idx))
                                        .max_width(plain_w)
                                        .auto_shrink([false, true])
                                        .show(ui, |ui| {
                                            ui.add(egui::Label::new(plain_galley).selectable(true));
                                        });
                                });
                            });
                    } else if !trimmed.starts_with('<') && trimmed.len() <= 4096 {
                        egui::CollapsingHeader::new(
                            RichText::new("text/plain representation")
                                .size(11.5_f32)
                                .color(p.muted),
                        )
                        .id_salt(("nb-plain-alt", cell_index, out_idx))
                        .default_open(false)
                        .show(ui, |ui| {
                            egui::Frame::new()
                                .fill(p.plinth)
                                .stroke(Stroke::new(0.75_f32, p.hairline))
                                .corner_radius(5)
                                .inner_margin(egui::Margin::symmetric(9, 6))
                                .show(ui, |ui| {
                                    let plain_w = ui.available_width().max(1.0_f32);
                                    ui.vertical(|ui| {
                                        ui.set_width(plain_w);
                                        let width_bucket = (plain_w / 8.0_f32)
                                            .floor()
                                            .clamp(1.0_f32, u16::MAX as f32)
                                            as u16;
                                        let wrap_w = ((width_bucket as f32) * 8.0_f32)
                                            .min(plain_w)
                                            .max(1.0_f32);
                                        let alt_galley = output_galleys.get_or_insert_with(
                                            OutputGalleyKey {
                                                cell_idx,
                                                out_idx,
                                                slot: 4,
                                                dark,
                                                query_rev,
                                                raw_tex: false,
                                                width_bucket,
                                            },
                                            || {
                                                let mut job = build_ansi_layout_job(
                                                    effective_lines,
                                                    12.0_f32,
                                                    p.ink_on(p.muted, p.plinth),
                                                    p.plinth,
                                                    q_lower,
                                                    p,
                                                    dark,
                                                );
                                                job.wrap.max_width = wrap_w;
                                                ui.fonts_mut(|f| f.layout_job(job))
                                            },
                                        );
                                        ui.add(egui::Label::new(alt_galley).selectable(true));
                                    });
                                });
                        });
                    }
                }
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Notebook-specific Layout & Notice Helpers
// ---------------------------------------------------------------------------

fn measure_compact_seg_button_w(ui: &Ui, label: &str) -> f32 {
    let text_w = egui::WidgetText::from(design::semibold(label, 11.5_f32))
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        )
        .size()
        .x;
    text_w + ui.spacing().button_padding.x * 2.0_f32 + 4.0_f32
}

fn measure_neutral_pill_w(ui: &Ui, label: &str) -> f32 {
    let text_w = egui::WidgetText::from(RichText::new(label).monospace().size(11.0_f32))
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        )
        .size()
        .x;
    text_w + 14.0_f32
}

/// Single-row left/right header strip using `egui::Sides`, falling back to
/// width-bounded stacked rows on narrow panes so pills and action buttons
/// never overlap or widen the parent container.
fn render_header_strip(
    ui: &mut Ui,
    available_w: f32,
    stack_below_w: f32,
    height: f32,
    add_left: impl FnOnce(&mut Ui),
    add_right: impl FnOnce(&mut Ui),
) {
    let row_w = available_w.max(1.0_f32);
    if row_w >= stack_below_w {
        egui::Sides::new()
            .shrink_left()
            .height(height)
            .spacing(8.0_f32)
            .show(ui, add_left, add_right);
    } else {
        ui.allocate_ui_with_layout(
            egui::vec2(row_w, 0.0_f32),
            egui::Layout::top_down(Align::Min),
            |ui| {
                ui.set_max_width(row_w);
                ui.horizontal_wrapped(add_left);
                ui.add_space(4.0_f32);
                if row_w >= 180.0_f32 {
                    ui.allocate_ui_with_layout(
                        egui::vec2(row_w, ui.spacing().interact_size.y),
                        egui::Layout::right_to_left(Align::Center),
                        add_right,
                    );
                } else {
                    ui.horizontal_wrapped(add_right);
                }
            },
        );
    }
}

fn render_notebook_notice(
    ui: &mut Ui,
    badge: &str,
    color: Color32,
    headline: &str,
    detail: &str,
) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let plate = egui::Frame::new()
        .fill(p.panel)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(8)
        .inner_margin(egui::Margin::symmetric(20, 16))
        .show(ui, |ui| {
            let notice_w = ui.available_width().clamp(1.0_f32, NOTEBOOK_MAX_W);
            ui.vertical(|ui| {
                ui.set_width(notice_w);
                ui.horizontal_wrapped(|ui| {
                    tinted_pill(ui, badge, color, p);
                    ui.add(
                        egui::Label::new(design::semibold(headline, 15.5_f32).color(p.text)).wrap(),
                    );
                });
                ui.add_space(4.0_f32);
                ui.add(
                    egui::Label::new(
                        RichText::new(detail)
                            .size(theme::SMALL_TEXT)
                            .color(p.muted),
                    )
                    .wrap(),
                );
            });
        });
    design::specimen_card_chrome(
        ui.painter(),
        plate.response.rect,
        8.0_f32,
        Some(color),
        p,
        dark,
    );
}
