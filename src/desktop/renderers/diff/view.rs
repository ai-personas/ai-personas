//! Virtualized diff viewer (`DiffView`), `DiffRenderer`, toolbars, and Markdown preview UI.

use super::layout::{
    build_display_rows, build_highlighted_job, build_hunk_display_rows, build_rich_diff_job,
    clip_display_line, compute_all_inline_changes, detect_file_format, find_matches_ci,
    format_usize, DiffMatch, DiffSyntaxKind, DisplayRow, FileFormatMeta, SplitHalf,
};
use super::parse::{
    display_cols, is_unified_diff, parse, DiffFile, DiffFileStatus, DiffHunk, DiffLine,
    DiffLineKind, ParsedDiff,
};
use super::MAX_DISPLAY_LINE_BYTES;
use crate::desktop::renderers::{
    shell, FileProbe, FileRenderer, MetadataChip, RenderInput, RenderProfile, RenderedView,
    RendererDescriptor, RendererGroup, ShellAction, ViewCapabilities, ViewCommand,
};
use crate::desktop::{design, theme};
use eframe::egui::{self, Align, Color32, CornerRadius, FontId, Rect, RichText, Stroke, Ui};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::Range;
use std::sync::Arc;

const MAX_DIFF_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SEARCH_MATCHES: usize = 20_000;
const MAX_ROW_GALLEY_CACHE: usize = 1024;
const MAX_GUTTER_GALLEY_CACHE: usize = 1024;
const MAX_SPLIT_WIDTH_CONVERGE_REPAINTS: u8 = 2;
const CORAL: Color32 = Color32::from_rgb(228, 108, 102);
const HUNK_BLUE: Color32 = Color32::from_rgb(96, 156, 224);

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct RowGalleyKey {
    file_idx: usize,
    hunk_idx: usize,
    line_idx: usize,
    slice_start: usize,
    slice_end: usize,
    side: u8, // 0 = unified, 1 = split-left, 2 = split-right
    has_match: bool,
    has_active_match: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct RowGalleyCacheState {
    dark: bool,
    query_rev: u64,
    active_match: usize,
    galley_epoch: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct SplitWidthConvergeEpoch {
    avail_w_px: i32,
    effective_split: bool,
    wrap: bool,
    preview_mixed: bool,
    galley_epoch: u64,
}

#[derive(Default)]
struct DiffRenderCache {
    cached_char_w: Option<(u64, f32, f32)>,
    galley_state: Option<RowGalleyCacheState>,
    row_galleys: HashMap<RowGalleyKey, Arc<egui::Galley>>,
    row_galley_order: VecDeque<RowGalleyKey>,
    gutter_epoch: Option<u64>,
    gutter_galleys: HashMap<usize, Arc<egui::Galley>>,
    gutter_order: VecDeque<usize>,
    /// Pre-shaped placeholder-colored glyphs for `["+", "−", "\\", "·"]`.
    sign_galleys: [Option<Arc<egui::Galley>>; 4],
    /// Measured widest laid-out unified-mode line text in logical pixels.
    observed_max_text_w: f32,
    /// Measured widest laid-out split-mode line text in logical pixels.
    observed_split_text_w: f32,
    /// Measured inner code column width of a split half (accounting for scrollbars).
    observed_split_half_text_w: f32,
    /// Viewport-width epoch for bounding consecutive split-width convergence repaints.
    split_converge_epoch: Option<SplitWidthConvergeEpoch>,
    /// Cumulative frame number of the last split-width convergence trigger.
    split_converge_frame: u64,
    /// Consecutive split-width convergence repaint streak in `split_converge_epoch`.
    split_converge_streak: u8,
}

impl DiffRenderCache {
    fn sync_frame(
        &mut self,
        ui: &Ui,
        mono_font: &FontId,
        dark: bool,
        query_rev: u64,
        active_match: usize,
    ) -> (f32, f32) {
        let galley_epoch = theme::galley_epoch(ui.ctx());
        let (char_w, glyph_h) = match self.cached_char_w {
            Some((ep, w, h)) if ep == galley_epoch => (w, h),
            _ => {
                let sz = ui
                    .painter()
                    .layout_no_wrap("0".to_owned(), mono_font.clone(), Color32::PLACEHOLDER)
                    .size();
                let w = sz.x.max(7.5_f32);
                let h = sz.y;
                self.cached_char_w = Some((galley_epoch, w, h));
                (w, h)
            }
        };
        let state = RowGalleyCacheState {
            dark,
            query_rev,
            active_match,
            galley_epoch,
        };
        if self.galley_state != Some(state) {
            self.row_galleys.clear();
            self.row_galley_order.clear();
            self.galley_state = Some(state);
        }
        if self.gutter_epoch != Some(galley_epoch) {
            self.gutter_galleys.clear();
            self.gutter_order.clear();
            self.sign_galleys = [None, None, None, None];
            self.observed_max_text_w = 0.0_f32;
            self.observed_split_text_w = 0.0_f32;
            self.observed_split_half_text_w = 0.0_f32;
            self.split_converge_epoch = None;
            self.split_converge_frame = 0;
            self.split_converge_streak = 0;
            self.gutter_epoch = Some(galley_epoch);
        }
        (char_w, glyph_h)
    }

    #[allow(clippy::too_many_arguments)]
    fn should_repaint_for_width_convergence(
        &mut self,
        ctx: &egui::Context,
        avail_w: f32,
        effective_split: bool,
        wrap: bool,
        preview_mixed: bool,
        prev_unified_w: f32,
        prev_split_w: f32,
        prev_half_w: f32,
    ) -> bool {
        let text_grew = self.observed_max_text_w > prev_unified_w + 1.0_f32
            || self.observed_split_text_w > prev_split_w + 1.0_f32;
        let split_half_changed = (self.observed_split_half_text_w - prev_half_w).abs() > 1.0_f32;
        if !text_grew && !split_half_changed {
            return false;
        }
        // Bound consecutive split-width convergence repaints to at most 2 frames per
        // viewport-width epoch so scrollbar appearance toggling cannot oscillate indefinitely.
        let split_converge_repaint = if split_half_changed {
            let epoch = SplitWidthConvergeEpoch {
                avail_w_px: avail_w.round() as i32,
                effective_split,
                wrap,
                preview_mixed,
                galley_epoch: self.gutter_epoch.unwrap_or(0),
            };
            let frame = ctx.cumulative_frame_nr();
            let streak = if self.split_converge_epoch == Some(epoch) {
                if self.split_converge_streak > 0
                    && frame <= self.split_converge_frame.saturating_add(1)
                {
                    self.split_converge_streak.saturating_add(1)
                } else if self.split_converge_streak > MAX_SPLIT_WIDTH_CONVERGE_REPAINTS {
                    self.split_converge_streak
                } else {
                    1
                }
            } else {
                1
            };
            self.split_converge_epoch = Some(epoch);
            self.split_converge_frame = frame;
            self.split_converge_streak =
                streak.min(MAX_SPLIT_WIDTH_CONVERGE_REPAINTS.saturating_add(1));
            streak <= MAX_SPLIT_WIDTH_CONVERGE_REPAINTS
        } else {
            false
        };
        text_grew || split_converge_repaint
    }

    fn get_or_build_row_galley(
        &mut self,
        ui: &mut Ui,
        key: RowGalleyKey,
        build: impl FnOnce() -> egui::text::LayoutJob,
    ) -> Arc<egui::Galley> {
        if let Some(cached) = self.row_galleys.get(&key) {
            return Arc::clone(cached);
        }
        let job = build();
        let shaped = ui.fonts_mut(|f| f.layout_job(job));
        while self.row_galleys.len() >= MAX_ROW_GALLEY_CACHE {
            if let Some(evict) = self.row_galley_order.pop_front() {
                self.row_galleys.remove(&evict);
            } else {
                break;
            }
        }
        self.row_galley_order.push_back(key);
        self.row_galleys.insert(key, Arc::clone(&shaped));
        shaped
    }

    fn gutter_number_galley(
        &mut self,
        painter: &egui::Painter,
        mono_font: &FontId,
        line_no: usize,
    ) -> Arc<egui::Galley> {
        if let Some(cached) = self.gutter_galleys.get(&line_no) {
            return Arc::clone(cached);
        }
        let shaped = painter.layout_no_wrap(
            line_no.to_string(),
            mono_font.clone(),
            Color32::PLACEHOLDER,
        );
        while self.gutter_galleys.len() >= MAX_GUTTER_GALLEY_CACHE {
            if let Some(evict) = self.gutter_order.pop_front() {
                self.gutter_galleys.remove(&evict);
            } else {
                break;
            }
        }
        self.gutter_order.push_back(line_no);
        self.gutter_galleys.insert(line_no, Arc::clone(&shaped));
        shaped
    }

    fn sign_galley(
        &mut self,
        painter: &egui::Painter,
        mono_font: &FontId,
        slot: usize,
        glyph: &'static str,
    ) -> Arc<egui::Galley> {
        if let Some(cached) = &self.sign_galleys[slot] {
            return Arc::clone(cached);
        }
        let shaped = painter.layout_no_wrap(
            glyph.to_owned(),
            mono_font.clone(),
            Color32::PLACEHOLDER,
        );
        self.sign_galleys[slot] = Some(Arc::clone(&shaped));
        shaped
    }
}

/// Reusable virtualized Unified & Git Diff viewer.
///
/// Implements `RenderedView` for `RendererRegistry` and can also be embedded
/// directly by `file_history/view.rs` via `DiffView::from_aligned_lines`.
pub struct DiffView {
    source: String,
    parsed: ParsedDiff,
    file_formats: Vec<FileFormatMeta>,
    inline_changes: HashMap<(usize, usize, usize), Vec<Range<usize>>>,
    compact: bool,
    split: bool,
    wrap: bool,
    show_single_file_header: bool,
    collapsed_files: HashSet<usize>,
    md_preview_files: HashSet<usize>,
    display_rows: Vec<DisplayRow>,
    file_row_offsets: Vec<usize>,
    built_split: bool,
    built_wrap_cols: usize,
    query: String,
    query_rev: u64,
    matches: Vec<DiffMatch>,
    matches_by_row: HashMap<usize, Range<usize>>,
    matches_capped: bool,
    active_match: usize,
    pending_scroll_row: Option<usize>,
    show_toolbar: bool,
    truncated: bool,
    id_salt: String,
    max_display_cells: usize,
    max_code_cells: usize,
    split_scroll_x: f32,
    render_cache: DiffRenderCache,
    preview_hunk_cache_key: Option<(bool, bool, usize)>,
    preview_hunk_cache: HashMap<(usize, usize), Vec<DisplayRow>>,
}

impl DiffView {
    pub fn from_parsed(source: impl Into<String>, parsed: ParsedDiff) -> Self {
        let file_formats: Vec<FileFormatMeta> = parsed
            .files
            .iter()
            .map(detect_file_format)
            .collect();
        let default_wrap = !file_formats.is_empty() && file_formats.iter().all(|f| f.is_prose);
        let inline_changes = compute_all_inline_changes(&parsed);
        let (max_display_cells, max_code_cells) = compute_max_display_cells(&parsed);
        let mut view = Self {
            source: source.into(),
            parsed,
            file_formats,
            inline_changes,
            compact: false,
            split: false,
            wrap: default_wrap,
            show_single_file_header: true,
            collapsed_files: HashSet::new(),
            md_preview_files: HashSet::new(),
            display_rows: Vec::new(),
            file_row_offsets: Vec::new(),
            built_split: false,
            built_wrap_cols: 0,
            query: String::new(),
            query_rev: 0,
            matches: Vec::new(),
            matches_by_row: HashMap::new(),
            matches_capped: false,
            active_match: 0,
            pending_scroll_row: None,
            show_toolbar: true,
            truncated: false,
            id_salt: "diff-view".to_owned(),
            max_display_cells,
            max_code_cells,
            split_scroll_x: 0.0_f32,
            render_cache: DiffRenderCache::default(),
            preview_hunk_cache_key: None,
            preview_hunk_cache: HashMap::new(),
        };
        view.rebuild_display_rows(false, 0);
        view
    }

    /// Build a `DiffView` directly from aligned `(old_line, new_line, text, gap)` rows,
    /// matching `file_history::compare::Content::Lines`.
    pub fn from_aligned_lines(
        title: impl Into<String>,
        rows: impl IntoIterator<Item = (Option<usize>, Option<usize>, String, bool)>,
    ) -> Self {
        let title = title.into();
        let mut hunks: Vec<DiffHunk> = Vec::new();
        let mut cur_lines: Vec<DiffLine> = Vec::new();
        let mut added = 0_usize;
        let mut removed = 0_usize;
        let mut max_old = 0_usize;
        let mut max_new = 0_usize;
        let mut max_cols = 0_usize;

        let push_hunk = |hunks: &mut Vec<DiffHunk>, lines: &mut Vec<DiffLine>| {
            if lines.is_empty() {
                return;
            }
            let old_start = lines.iter().find_map(|l| l.old_line).unwrap_or(0);
            let new_start = lines.iter().find_map(|l| l.new_line).unwrap_or(0);
            let old_count = lines.iter().filter(|l| l.old_line.is_some()).count();
            let new_count = lines.iter().filter(|l| l.new_line.is_some()).count();
            let header = format!("@@ -{old_start},{old_count} +{new_start},{new_count} @@");
            hunks.push(DiffHunk {
                header,
                section_heading: String::new(),
                lines: std::mem::take(lines),
            });
        };

        let mut source = format!("--- a/{title}\n+++ b/{title}\n");
        for (old_line, new_line, text, gap) in rows {
            if gap && !cur_lines.is_empty() {
                push_hunk(&mut hunks, &mut cur_lines);
            }
            if let Some(n) = old_line {
                max_old = max_old.max(n);
            }
            if let Some(n) = new_line {
                max_new = max_new.max(n);
            }
            max_cols = max_cols.max(display_cols(&text));
            let kind = match (old_line, new_line) {
                (None, Some(_)) => {
                    added += 1;
                    source.push('+');
                    DiffLineKind::Added
                }
                (Some(_), None) => {
                    removed += 1;
                    source.push('-');
                    DiffLineKind::Removed
                }
                _ => {
                    source.push(' ');
                    DiffLineKind::Context
                }
            };
            source.push_str(&text);
            source.push('\n');
            cur_lines.push(DiffLine {
                kind,
                old_line,
                new_line,
                text,
            });
        }
        push_hunk(&mut hunks, &mut cur_lines);

        let file = DiffFile {
            old_path: title.clone(),
            new_path: title.clone(),
            display_path: title,
            status: DiffFileStatus::Modified,
            meta_lines: Vec::new(),
            hunks,
            added,
            removed,
        };
        let parsed = ParsedDiff {
            preamble: Vec::new(),
            files: vec![file],
            total_added: added,
            total_removed: removed,
            max_old_line: max_old,
            max_new_line: max_new,
            max_line_cols: max_cols,
        };
        Self::from_parsed(source, parsed)
    }

    pub fn with_toolbar(mut self, show_toolbar: bool) -> Self {
        self.show_toolbar = show_toolbar;
        self
    }

    pub fn with_single_file_header(mut self, show: bool) -> Self {
        if self.show_single_file_header != show {
            self.show_single_file_header = show;
            let split = self.built_split;
            let cols = self.built_wrap_cols;
            self.rebuild_display_rows(split, cols);
            self.recompute_matches();
        }
        self
    }

    pub fn with_truncated(mut self, truncated: bool) -> Self {
        self.truncated = truncated;
        self
    }

    pub fn with_id_salt(mut self, salt: impl Into<String>) -> Self {
        self.id_salt = salt.into();
        self
    }

    pub fn set_compact(&mut self, compact: bool) {
        if self.compact != compact {
            self.compact = compact;
            let split = self.built_split;
            let cols = self.built_wrap_cols;
            self.rebuild_display_rows(split, cols);
            self.recompute_matches();
        }
    }

    pub fn is_compact(&self) -> bool {
        self.compact
    }

    pub fn set_split(&mut self, split: bool) {
        if self.split != split {
            self.split = split;
            if !split {
                self.split_scroll_x = 0.0_f32;
            }
            let cols = self.built_wrap_cols;
            self.rebuild_display_rows(split, cols);
            self.recompute_matches();
        }
    }

    pub fn is_split(&self) -> bool {
        self.split
    }

    pub fn set_wrap(&mut self, wrap: bool) {
        if self.wrap != wrap {
            self.wrap = wrap;
            if wrap {
                self.split_scroll_x = 0.0_f32;
            }
            let split = self.built_split;
            let cols = if wrap { self.built_wrap_cols } else { 0 };
            self.rebuild_display_rows(split, cols);
            self.recompute_matches();
        }
    }

    pub fn toggle_wrap(&mut self) {
        self.set_wrap(!self.wrap);
    }

    pub fn wrap(&self) -> bool {
        self.wrap
    }

    pub fn set_query(&mut self, query: impl Into<String>) {
        let next = query.into();
        if self.query == next {
            return;
        }
        self.query = next;
        self.query_rev = self.query_rev.wrapping_add(1);
        self.recompute_matches();
        if let Some(first) = self.matches.first() {
            self.active_match = 0;
            self.pending_scroll_row = Some(first.display_row);
        } else {
            self.active_match = 0;
        }
    }

    pub fn next_match(&mut self) {
        if self.matches.is_empty() {
            return;
        }
        self.active_match = (self.active_match + 1) % self.matches.len();
        self.pending_scroll_row = Some(self.matches[self.active_match].display_row);
    }

    pub fn prev_match(&mut self) {
        if self.matches.is_empty() {
            return;
        }
        self.active_match = if self.active_match == 0 {
            self.matches.len().saturating_sub(1)
        } else {
            self.active_match.saturating_sub(1)
        };
        self.pending_scroll_row = Some(self.matches[self.active_match].display_row);
    }

    pub fn jump_to_file(&mut self, file_idx: usize) {
        if self.collapsed_files.remove(&file_idx) {
            let split = self.built_split;
            let cols = self.built_wrap_cols;
            self.rebuild_display_rows(split, cols);
            self.recompute_matches();
        }
        if let Some(&row) = self.file_row_offsets.get(file_idx) {
            self.pending_scroll_row = Some(row);
        }
    }

    pub fn ui(&mut self, ui: &mut Ui) {
        let mut ignored = Vec::new();
        self.show(ui, &mut ignored);
    }

    pub fn show(&mut self, ui: &mut Ui, actions: &mut Vec<ShellAction>) {
        let dark = ui.visuals().dark_mode;
        let p = theme::palette(ui);

        if self.show_toolbar {
            self.render_summary_strip(ui, p, dark, actions);
            ui.add_space(6.0_f32);
        }
        if self.truncated && !shell::shell_truncation_banner_active(ui.ctx()) {
            if let Some(msg) = self.truncation_notice() {
                crate::desktop::renderers::chrome_kit::amber_notice_banner(ui, &msg);
            }
        }

        let find_top_inset = if !self.show_toolbar {
            shell::hud_safe_zones(ui.ctx()).top_right_inset
        } else {
            0.0_f32
        };
        let top_clearance = if find_top_inset > 0.0_f32 {
            find_top_inset.clamp(38.0_f32, 48.0_f32)
        } else {
            0.0_f32
        };

        let plate = egui::Frame::new()
            .fill(p.canvas)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(6)
            .inner_margin(1)
            .show(ui, |ui| {
                ui.set_width(ui.available_width().max(1.0_f32));
                ui.spacing_mut().item_spacing.y = 0.0_f32;
                if top_clearance > 0.0_f32 {
                    self.render_find_clearance_band(ui, top_clearance, p, dark);
                }
                if !self.show_toolbar && self.parsed.files.len() > 1 {
                    self.render_multi_file_hairline_bar(ui, p, dark);
                }
                if self.md_preview_files.is_empty() {
                    self.render_virtualized_body(ui, p, dark);
                } else {
                    self.render_preview_mixed_body(ui, p, dark);
                }
            });
        let plate_rect = plate.response.rect;
        design::specimen_card_chrome(ui.painter(), plate_rect, 6.0_f32, None, p, dark);

        if !self.show_toolbar
            && self.show_single_file_header
            && self.parsed.files.len() <= 1
            && top_clearance <= 0.0_f32
        {
            self.render_floating_single_file_pill(ui, plate_rect, p, dark);
        }
    }

    fn rebuild_display_rows(&mut self, effective_split: bool, wrap_cols: usize) {
        self.built_split = effective_split;
        self.built_wrap_cols = wrap_cols;
        let wrap_opt = if self.wrap && wrap_cols > 0 {
            Some(wrap_cols)
        } else {
            None
        };
        build_display_rows(
            &self.parsed,
            self.compact,
            self.show_single_file_header,
            &self.collapsed_files,
            effective_split,
            wrap_opt,
            &mut self.display_rows,
            &mut self.file_row_offsets,
        );
    }

    fn recompute_matches(&mut self) {
        self.matches.clear();
        self.matches_by_row.clear();
        self.matches_capped = false;
        if self.query.is_empty() {
            return;
        }
        let needle = self.query.clone();
        let mut matches = std::mem::take(&mut self.matches);
        let mut matches_by_row = std::mem::take(&mut self.matches_by_row);
        let mut matches_capped = false;
        let push_slice = |matches: &mut Vec<DiffMatch>,
                          matches_capped: &mut bool,
                          row_idx: usize,
                          side: u8,
                          slice_text: &str,
                          byte_offset: usize| {
            if *matches_capped || slice_text.is_empty() {
                return;
            }
            for (s, e) in find_matches_ci(slice_text, &needle) {
                if matches.len() >= MAX_SEARCH_MATCHES {
                    *matches_capped = true;
                    break;
                }
                matches.push(DiffMatch {
                    display_row: row_idx,
                    side,
                    start: byte_offset + s,
                    end: byte_offset + e,
                });
            }
        };
        for (row_idx, row) in self.display_rows.iter().enumerate() {
            let start_idx = matches.len();
            match row {
                DisplayRow::Preamble(idx) => {
                    if let Some(text) = self.parsed.preamble.get(*idx) {
                        push_slice(&mut matches, &mut matches_capped, row_idx, 0, text, 0);
                    }
                }
                DisplayRow::FileHeader { file_idx } => {
                    if let Some(file) = self.parsed.files.get(*file_idx) {
                        push_slice(
                            &mut matches,
                            &mut matches_capped,
                            row_idx,
                            0,
                            &file.display_path,
                            0,
                        );
                    }
                }
                DisplayRow::FileMeta { file_idx, meta_idx } => {
                    if let Some(text) = self
                        .parsed
                        .files
                        .get(*file_idx)
                        .and_then(|f| f.meta_lines.get(*meta_idx))
                    {
                        push_slice(&mut matches, &mut matches_capped, row_idx, 0, text, 0);
                    }
                }
                DisplayRow::HunkHeader { file_idx, hunk_idx } => {
                    if let Some(hunk) = self
                        .parsed
                        .files
                        .get(*file_idx)
                        .and_then(|f| f.hunks.get(*hunk_idx))
                    {
                        push_slice(
                            &mut matches,
                            &mut matches_capped,
                            row_idx,
                            0,
                            &hunk.header,
                            0,
                        );
                    }
                }
                DisplayRow::DiffLine {
                    file_idx,
                    hunk_idx,
                    line_idx,
                    slice,
                    ..
                } => {
                    if let Some(line) = self
                        .parsed
                        .files
                        .get(*file_idx)
                        .and_then(|f| f.hunks.get(*hunk_idx))
                        .and_then(|h| h.lines.get(*line_idx))
                    {
                        let clipped = clip_display_line(&line.text);
                        if slice.end <= clipped.len()
                            && clipped.is_char_boundary(slice.start)
                            && clipped.is_char_boundary(slice.end)
                        {
                            push_slice(
                                &mut matches,
                                &mut matches_capped,
                                row_idx,
                                0,
                                &clipped[slice.clone()],
                                slice.start,
                            );
                        }
                    }
                }
                DisplayRow::SplitPair {
                    file_idx,
                    hunk_idx,
                    left,
                    right,
                    ..
                } => {
                    if let Some(hunk) = self
                        .parsed
                        .files
                        .get(*file_idx)
                        .and_then(|f| f.hunks.get(*hunk_idx))
                    {
                        if let Some(l) = left {
                            if let Some(line) = hunk.lines.get(l.line_idx) {
                                let clipped = clip_display_line(&line.text);
                                if l.slice.end <= clipped.len()
                                    && clipped.is_char_boundary(l.slice.start)
                                    && clipped.is_char_boundary(l.slice.end)
                                {
                                    push_slice(
                                        &mut matches,
                                        &mut matches_capped,
                                        row_idx,
                                        0,
                                        &clipped[l.slice.clone()],
                                        l.slice.start,
                                    );
                                }
                            }
                        }
                        if let Some(r) = right {
                            if let Some(line) = hunk.lines.get(r.line_idx) {
                                let clipped = clip_display_line(&line.text);
                                if r.slice.end <= clipped.len()
                                    && clipped.is_char_boundary(r.slice.start)
                                    && clipped.is_char_boundary(r.slice.end)
                                {
                                    push_slice(
                                        &mut matches,
                                        &mut matches_capped,
                                        row_idx,
                                        1,
                                        &clipped[r.slice.clone()],
                                        r.slice.start,
                                    );
                                }
                            }
                        }
                    }
                }
                DisplayRow::CollapsedContext { .. } | DisplayRow::Spacer => {}
            }
            let end_idx = matches.len();
            if end_idx > start_idx {
                matches_by_row.insert(row_idx, start_idx..end_idx);
            }
            if matches_capped {
                break;
            }
        }
        self.matches = matches;
        self.matches_by_row = matches_by_row;
        self.matches_capped = matches_capped;
        if self.active_match >= self.matches.len() {
            self.active_match = 0;
        }
    }

    fn render_summary_strip(
        &mut self,
        ui: &mut Ui,
        p: theme::Palette,
        dark: bool,
        actions: &mut Vec<ShellAction>,
    ) {
        let strip_w = ui.available_width();
        let mut jump_to: Option<usize> = None;
        let add_chip_bg = theme::GREEN.gamma_multiply(if dark { 0.16 } else { 0.12 });
        let add_chip_fg = p.ink_on(theme::GREEN, add_chip_bg);
        let del_chip_bg = CORAL.gamma_multiply(if dark { 0.16 } else { 0.12 });
        let del_chip_fg = p.ink_on(CORAL, del_chip_bg);

        let strip = egui::Frame::new()
            .fill(p.panel)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(6)
            .inner_margin(egui::Margin::symmetric(10, 7))
            .show(ui, |ui| {
                ui.set_width(ui.available_width().max(1.0_f32));
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);

                    let file_n = self.parsed.files.len();
                    stat_chip(
                        ui,
                        &format!(
                            "{} {}",
                            file_n,
                            if file_n == 1 { "file" } else { "files" }
                        ),
                        p.plinth,
                        p.ink_on(p.text, p.plinth),
                        p.hairline,
                    );
                    stat_chip(
                        ui,
                        &format!("+{}", format_usize(self.parsed.total_added)),
                        add_chip_bg,
                        add_chip_fg,
                        theme::GREEN.gamma_multiply(0.32_f32),
                    );
                    stat_chip(
                        ui,
                        &format!("−{}", format_usize(self.parsed.total_removed)),
                        del_chip_bg,
                        del_chip_fg,
                        CORAL.gamma_multiply(0.32_f32),
                    );
                    if self.truncated {
                        let w_bg = p.amber.gamma_multiply(if dark { 0.18 } else { 0.13 });
                        stat_chip(
                            ui,
                            "TRUNCATED",
                            w_bg,
                            p.ink_on(p.amber, w_bg),
                            p.amber.gamma_multiply(0.35_f32),
                        );
                    }

                    // Compact / Expanded + Split + Wrap toggles
                    let mut compact = self.compact;
                    ui.selectable_value(&mut compact, false, "Expanded");
                    ui.selectable_value(&mut compact, true, "Compact");
                    if compact != self.compact {
                        self.set_compact(compact);
                    }
                    if strip_w >= 680.0_f32 || self.split {
                        let mut split = self.split;
                        ui.toggle_value(&mut split, "Split");
                        if split != self.split {
                            self.set_split(split);
                        }
                    }
                    let mut wrap = self.wrap;
                    ui.toggle_value(&mut wrap, "Wrap");
                    if wrap != self.wrap {
                        self.set_wrap(wrap);
                    }

                    // Search highlight field
                    let mut query_draft = self.query.clone();
                    let find_resp = ui.add(
                        egui::TextEdit::singleline(&mut query_draft)
                            .hint_text("Find in diff…")
                            .desired_width(136.0_f32),
                    );
                    if find_resp.changed() {
                        self.set_query(query_draft);
                    }
                    if find_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        if ui.input(|i| i.modifiers.shift) {
                            self.prev_match();
                        } else {
                            self.next_match();
                        }
                        find_resp.request_focus();
                    }

                    if !self.query.is_empty() {
                        let count = self.matches.len();
                        let label = if count == 0 {
                            "0 matches".to_owned()
                        } else {
                            let suffix = if self.matches_capped { "+" } else { "" };
                            format!("{} / {}{}", self.active_match + 1, count, suffix)
                        };
                        let tone = if count == 0 { CORAL } else { p.amber };
                        let bg = tone.gamma_multiply(if dark { 0.18 } else { 0.13 });
                        stat_chip(ui, &label, bg, p.ink_on(tone, bg), tone.gamma_multiply(0.35));
                        if ui
                            .add_enabled(count > 0, egui::Button::new("▲").small())
                            .on_hover_text("Previous match")
                            .clicked()
                        {
                            self.prev_match();
                        }
                        if ui
                            .add_enabled(count > 0, egui::Button::new("▼").small())
                            .on_hover_text("Next match")
                            .clicked()
                        {
                            self.next_match();
                        }
                        if ui.small_button("×").on_hover_text("Clear search").clicked() {
                            self.set_query(String::new());
                        }
                    }

                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        let copy_tip = if self.truncated {
                            "Copy loaded diff (truncated at 16 MiB)"
                        } else {
                            "Copy complete unified diff"
                        };
                        if ui
                            .small_button("Copy patch")
                            .on_hover_text(copy_tip)
                            .clicked()
                        {
                            ui.ctx().copy_text(self.source.clone());
                            actions.push(ShellAction::Toast(
                                if self.truncated {
                                    "Copied loaded diff (truncated at 16 MiB) to clipboard"
                                } else {
                                    "Copied diff to clipboard"
                                }
                                .into(),
                            ));
                        }
                    });
                });

                // Clickable changed-files jump pills (only for multi-file diffs)
                if self.parsed.files.len() > 1 {
                    ui.add_space(6.0_f32);
                    let pills_id =
                        egui::Id::new((&self.id_salt, "file-pills", self.parsed.files.len()));
                    egui::ScrollArea::horizontal()
                        .id_salt(pills_id)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0_f32;
                                jump_to = self.render_file_jump_pills(ui, p, None);
                            });
                        });
                }
            });
        design::specimen_card_chrome(ui.painter(), strip.response.rect, 6.0_f32, None, p, dark);

        if let Some(idx) = jump_to {
            self.jump_to_file(idx);
        }
    }

    fn render_file_jump_pills(
        &self,
        ui: &mut Ui,
        p: theme::Palette,
        min_height: Option<f32>,
    ) -> Option<usize> {
        let mut jump_to: Option<usize> = None;
        let pill_text_fg = p.ink_on(p.text, p.header);
        let font = FontId::monospace(11.5_f32);

        for (idx, file) in self.parsed.files.iter().enumerate() {
            let short_name = file
                .display_path
                .rsplit('/')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or(&file.display_path);
            let fitted_name = theme::elide_filename_to_width(ui, short_name, 180.0_f32, |s| {
                RichText::new(s).font(font.clone())
            });
            let mut job = egui::text::LayoutJob::default();
            if file.status != DiffFileStatus::Modified {
                let st_col = status_color(file.status, p);
                job.append(
                    &format!("{} ", file.status.badge()),
                    0.0_f32,
                    egui::TextFormat {
                        font_id: FontId::new(10.0_f32, theme::font_mono_bold()),
                        color: p.ink_on(st_col, p.header),
                        ..Default::default()
                    },
                );
            }
            job.append(
                fitted_name.as_ref(),
                0.0_f32,
                egui::TextFormat {
                    font_id: font.clone(),
                    color: pill_text_fg,
                    ..Default::default()
                },
            );
            let mut btn = egui::Button::new(egui::WidgetText::from(job))
                .small()
                .fill(p.header)
                .stroke(Stroke::new(0.75_f32, p.hairline))
                .corner_radius(CornerRadius::same(5));
            if let Some(h) = min_height {
                btn = btn.min_size(egui::vec2(0.0_f32, h));
            }
            if ui
                .add(btn)
                .on_hover_text(format!(
                    "{}\n+{} added · −{} removed",
                    file.display_path, file.added, file.removed
                ))
                .clicked()
            {
                jump_to = Some(idx);
            }
        }
        jump_to
    }

    /// Slim frameless 28px hairline bar for hosted multi-file diffs:
    /// `[Compact]` + optional `[Split]` toggle + horizontal scrollable file-jump pills (`+N −M`).
    fn render_multi_file_hairline_bar(&mut self, ui: &mut Ui, p: theme::Palette, dark: bool) {
        let mut jump_to: Option<usize> = None;
        let mut next_compact = self.compact;
        let mut next_split = self.split;
        let bar_w = ui.available_width().max(1.0_f32);
        let bar_h = 28.0_f32;
        let allow_split = bar_w >= 680.0_f32;

        let bar_resp = ui.allocate_ui_with_layout(
            egui::vec2(bar_w, bar_h),
            egui::Layout::left_to_right(Align::Center),
            |ui| {
                ui.spacing_mut().interact_size.y = 22.0_f32;
                ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 0.0_f32);
                ui.spacing_mut().button_padding = egui::vec2(7.0_f32, 1.0_f32);

                ui.add_space(6.0_f32);

                let (c_fill, c_stroke, c_ink) = if self.compact {
                    let fill = p
                        .accent
                        .gamma_multiply(if dark { 0.22_f32 } else { 0.15_f32 });
                    (
                        fill,
                        Stroke::new(0.85_f32, p.accent.gamma_multiply(0.50_f32)),
                        p.ink_on(p.accent, fill),
                    )
                } else {
                    (
                        p.panel,
                        Stroke::new(0.75_f32, p.border),
                        p.ink_on(p.muted, p.panel),
                    )
                };
                let compact_lbl = if self.compact {
                    design::semibold("Compact", 11.5_f32).color(c_ink)
                } else {
                    design::medium("Compact", 11.5_f32).color(c_ink)
                };
                if ui
                    .add(
                        egui::Button::new(compact_lbl)
                            .fill(c_fill)
                            .stroke(c_stroke)
                            .corner_radius(CornerRadius::same(5))
                            .min_size(egui::vec2(0.0_f32, 22.0_f32))
                            .wrap_mode(egui::TextWrapMode::Extend),
                    )
                    .on_hover_text(if self.compact {
                        "Compact hunks active — click for full context"
                    } else {
                        "Collapse unchanged context lines"
                    })
                    .clicked()
                {
                    next_compact = !self.compact;
                }

                if allow_split {
                    let (s_fill, s_stroke, s_ink) = if self.split {
                        let fill = p
                            .accent
                            .gamma_multiply(if dark { 0.22_f32 } else { 0.15_f32 });
                        (
                            fill,
                            Stroke::new(0.85_f32, p.accent.gamma_multiply(0.50_f32)),
                            p.ink_on(p.accent, fill),
                        )
                    } else {
                        (
                            p.panel,
                            Stroke::new(0.75_f32, p.border),
                            p.ink_on(p.muted, p.panel),
                        )
                    };
                    let split_lbl = if self.split {
                        design::semibold("Split", 11.5_f32).color(s_ink)
                    } else {
                        design::medium("Split", 11.5_f32).color(s_ink)
                    };
                    if ui
                        .add(
                            egui::Button::new(split_lbl)
                                .fill(s_fill)
                                .stroke(s_stroke)
                                .corner_radius(CornerRadius::same(5))
                                .min_size(egui::vec2(0.0_f32, 22.0_f32))
                                .wrap_mode(egui::TextWrapMode::Extend),
                        )
                        .on_hover_text(if self.split {
                            "Side-by-side split view active — click for unified diff"
                        } else {
                            "Switch to side-by-side split diff"
                        })
                        .clicked()
                    {
                        next_split = !self.split;
                    }
                }

                // Hairline vertical divider
                let (sep_rect, _) =
                    ui.allocate_exact_size(egui::vec2(3.0_f32, 14.0_f32), egui::Sense::hover());
                ui.painter().line_segment(
                    [
                        egui::pos2(sep_rect.center().x, sep_rect.top()),
                        egui::pos2(sep_rect.center().x, sep_rect.bottom()),
                    ],
                    Stroke::new(1.0_f32, p.hairline),
                );

                let scroll_w = (ui.available_width() - 6.0_f32).max(40.0_f32);
                ui.allocate_ui_with_layout(
                    egui::vec2(scroll_w, 24.0_f32),
                    egui::Layout::left_to_right(Align::Center),
                    |ui| {
                        let pills_id = egui::Id::new((
                            &self.id_salt,
                            "hosted-file-pills",
                            self.parsed.files.len(),
                        ));
                        egui::ScrollArea::horizontal()
                            .id_salt(pills_id)
                            .max_height(24.0_f32)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().interact_size.y = 22.0_f32;
                                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                                    ui.spacing_mut().button_padding = egui::vec2(6.0_f32, 1.0_f32);
                                    jump_to = self.render_file_jump_pills(ui, p, Some(22.0_f32));
                                });
                            });
                    },
                );
            },
        );

        let r = bar_resp.response.rect;
        ui.painter().line_segment(
            [
                egui::pos2(r.left(), r.bottom() - 0.5_f32),
                egui::pos2(r.right(), r.bottom() - 0.5_f32),
            ],
            Stroke::new(1.0_f32, p.hairline),
        );

        if next_compact != self.compact {
            self.set_compact(next_compact);
        }
        if next_split != self.split {
            self.set_split(next_split);
        }
        if let Some(idx) = jump_to {
            self.jump_to_file(idx);
        }
    }

    /// Reserves clean vertical clearance above diff rows when the host's floating
    /// Find bar is open so Find never overhangs Diff line 1. On wide single-file
    /// diffs, docks the compact `[Preview] [Full | Compact | Split]` controls on
    /// the left side of the clearance band (leaving the right side free for Find);
    /// on narrow single-file diffs, renders a slim 26px control strip right below it.
    fn render_find_clearance_band(
        &mut self,
        ui: &mut Ui,
        clearance_h: f32,
        p: theme::Palette,
        dark: bool,
    ) {
        let avail_w = ui.available_width().max(1.0_f32);
        let want_single_controls =
            !self.show_toolbar && self.show_single_file_header && self.parsed.files.len() <= 1;
        let dock_inline = want_single_controls && avail_w >= 560.0_f32;
        let allow_split = avail_w >= 680.0_f32;
        let single_md_no_hdr = !self.show_single_file_header
            && self.parsed.files.len() == 1
            && self.file_formats.first().is_some_and(|f| f.is_markdown);
        let in_single_md_preview =
            self.parsed.files.len() == 1 && self.md_preview_files.contains(&0);
        let single_md_preview = single_md_no_hdr && in_single_md_preview;

        let active_fill = p
            .accent
            .gamma_multiply(if dark { 0.24_f32 } else { 0.16_f32 });
        let active_ink = p.ink_on(p.accent, active_fill);
        let inactive_ink = p.ink_on(p.muted, p.canvas);

        let mut next_compact = self.compact;
        let mut next_split = self.split;
        let mut toggle_md_preview = false;

        let draw_controls = |ui: &mut Ui,
                             next_compact: &mut bool,
                             next_split: &mut bool,
                             toggle_md_preview: &mut bool| {
            ui.spacing_mut().interact_size.y = 20.0_f32;
            ui.spacing_mut().item_spacing = egui::vec2(3.0_f32, 0.0_f32);
            ui.spacing_mut().button_padding = egui::vec2(7.0_f32, 1.0_f32);
            ui.add_space(8.0_f32);

            if single_md_no_hdr {
                let (pv_fill, pv_ink) = if single_md_preview {
                    (active_fill, active_ink)
                } else {
                    (Color32::TRANSPARENT, inactive_ink)
                };
                let pv_lbl = if single_md_preview {
                    design::semibold("Preview", 11.0_f32).color(pv_ink)
                } else {
                    design::medium("Preview", 11.0_f32).color(pv_ink)
                };
                if ui
                    .add(
                        egui::Button::new(pv_lbl)
                            .fill(pv_fill)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(8))
                            .min_size(egui::vec2(0.0_f32, 20.0_f32))
                            .wrap_mode(egui::TextWrapMode::Extend),
                    )
                    .on_hover_text("Toggle rendered Markdown diff preview")
                    .clicked()
                {
                    *toggle_md_preview = true;
                }
                let (sep_rect, _) =
                    ui.allocate_exact_size(egui::vec2(3.0_f32, 12.0_f32), egui::Sense::hover());
                ui.painter().line_segment(
                    [
                        egui::pos2(sep_rect.center().x, sep_rect.top()),
                        egui::pos2(sep_rect.center().x, sep_rect.bottom()),
                    ],
                    Stroke::new(1.0_f32, p.hairline),
                );
            }

            let (full_fill, full_ink) = if !self.compact {
                (active_fill, active_ink)
            } else {
                (Color32::TRANSPARENT, inactive_ink)
            };
            let full_lbl = if !self.compact {
                design::semibold("Full", 11.0_f32).color(full_ink)
            } else {
                design::medium("Full", 11.0_f32).color(full_ink)
            };
            if ui
                .add(
                    egui::Button::new(full_lbl)
                        .fill(full_fill)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(8))
                        .min_size(egui::vec2(0.0_f32, 20.0_f32))
                        .wrap_mode(egui::TextWrapMode::Extend),
                )
                .on_hover_text("Show full hunk context")
                .clicked()
            {
                *next_compact = false;
            }

            let (comp_fill, comp_ink) = if self.compact {
                (active_fill, active_ink)
            } else {
                (Color32::TRANSPARENT, inactive_ink)
            };
            let comp_lbl = if self.compact {
                design::semibold("Compact", 11.0_f32).color(comp_ink)
            } else {
                design::medium("Compact", 11.0_f32).color(comp_ink)
            };
            if ui
                .add(
                    egui::Button::new(comp_lbl)
                        .fill(comp_fill)
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(8))
                        .min_size(egui::vec2(0.0_f32, 20.0_f32))
                        .wrap_mode(egui::TextWrapMode::Extend),
                )
                .on_hover_text("Collapse unchanged context lines")
                .clicked()
            {
                *next_compact = true;
            }

            if allow_split && !in_single_md_preview {
                let (sep_rect, _) =
                    ui.allocate_exact_size(egui::vec2(3.0_f32, 12.0_f32), egui::Sense::hover());
                ui.painter().line_segment(
                    [
                        egui::pos2(sep_rect.center().x, sep_rect.top()),
                        egui::pos2(sep_rect.center().x, sep_rect.bottom()),
                    ],
                    Stroke::new(1.0_f32, p.hairline),
                );
                let (split_fill, split_ink) = if self.split {
                    (active_fill, active_ink)
                } else {
                    (Color32::TRANSPARENT, inactive_ink)
                };
                let split_lbl = if self.split {
                    design::semibold("Split", 11.0_f32).color(split_ink)
                } else {
                    design::medium("Split", 11.0_f32).color(split_ink)
                };
                if ui
                    .add(
                        egui::Button::new(split_lbl)
                            .fill(split_fill)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(8))
                            .min_size(egui::vec2(0.0_f32, 20.0_f32))
                            .wrap_mode(egui::TextWrapMode::Extend),
                    )
                    .on_hover_text(if self.split {
                        "Switch to unified diff"
                    } else {
                        "Switch to side-by-side split diff"
                    })
                    .clicked()
                {
                    *next_split = !self.split;
                }
            }
        };

        let band = ui.allocate_ui_with_layout(
            egui::vec2(avail_w, clearance_h),
            egui::Layout::left_to_right(Align::Center),
            |ui| {
                if dock_inline {
                    draw_controls(ui, &mut next_compact, &mut next_split, &mut toggle_md_preview);
                }
            },
        );
        let r = band.response.rect;
        ui.painter().line_segment(
            [
                egui::pos2(r.left(), r.bottom() - 0.5_f32),
                egui::pos2(r.right(), r.bottom() - 0.5_f32),
            ],
            Stroke::new(1.0_f32, p.hairline),
        );

        if want_single_controls && !dock_inline {
            let sub = ui.allocate_ui_with_layout(
                egui::vec2(avail_w, 26.0_f32),
                egui::Layout::left_to_right(Align::Center),
                |ui| {
                    draw_controls(ui, &mut next_compact, &mut next_split, &mut toggle_md_preview);
                },
            );
            let sr = sub.response.rect;
            ui.painter().line_segment(
                [
                    egui::pos2(sr.left(), sr.bottom() - 0.5_f32),
                    egui::pos2(sr.right(), sr.bottom() - 0.5_f32),
                ],
                Stroke::new(1.0_f32, p.hairline),
            );
        }

        if next_compact != self.compact {
            self.set_compact(next_compact);
        }
        if next_split != self.split {
            self.set_split(next_split);
        }
        if toggle_md_preview {
            if !self.md_preview_files.remove(&0) {
                self.md_preview_files.insert(0);
            }
        }
    }

    /// Floating 24px translucent top-right `Full | Compact | Split` pill for hosted
    /// single-file diffs (0px top bar), shifting cleanly below ViewerShell's Find bar
    /// via `hud_safe_zones(ui.ctx()).top_right_inset`.
    fn render_floating_single_file_pill(
        &mut self,
        ui: &mut Ui,
        plate_rect: Rect,
        p: theme::Palette,
        dark: bool,
    ) {
        let vis = plate_rect.intersect(ui.clip_rect());
        let top_inset = shell::hud_safe_zones(ui.ctx()).top_right_inset;
        if vis.width() < 140.0_f32 || vis.height() < 36.0_f32 + top_inset {
            return;
        }
        let pill_h = 24.0_f32;
        let top = vis.top() + 4.0_f32 + top_inset;
        let pill_rect = Rect::from_min_max(
            egui::pos2(vis.left() + 8.0_f32, top),
            egui::pos2(
                (vis.right() - 16.0_f32).max(vis.left() + 80.0_f32),
                (top + pill_h).min(vis.bottom()),
            ),
        );

        let pill_bg = Color32::from_rgba_unmultiplied(
            p.panel.r(),
            p.panel.g(),
            p.panel.b(),
            if dark { 232 } else { 240 },
        );
        let active_fill = p
            .accent
            .gamma_multiply(if dark { 0.24_f32 } else { 0.16_f32 });
        let active_ink = p.ink_on(p.accent, active_fill);
        let inactive_ink = p.ink_on(p.muted, pill_bg);

        let allow_split = vis.width() >= 680.0_f32;
        let single_md_no_hdr = !self.show_single_file_header
            && self.parsed.files.len() == 1
            && self.file_formats.first().is_some_and(|f| f.is_markdown);
        let in_single_md_preview =
            self.parsed.files.len() == 1 && self.md_preview_files.contains(&0);
        let single_md_preview = single_md_no_hdr && in_single_md_preview;

        let mut next_compact = self.compact;
        let mut next_split = self.split;
        let mut toggle_md_preview = false;

        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .id_salt((&self.id_salt, "floating-single-diff-pill"))
                .max_rect(pill_rect)
                .layout(egui::Layout::right_to_left(Align::Center)),
        );
        egui::Frame::new()
            .fill(pill_bg)
            .stroke(Stroke::new(0.85_f32, p.border))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(egui::Margin::symmetric(6, 2))
            .show(&mut child, |ui| {
                ui.spacing_mut().interact_size.y = 18.0_f32;
                ui.spacing_mut().item_spacing.x = 3.0_f32;
                ui.spacing_mut().button_padding = egui::vec2(6.0_f32, 0.0_f32);

                // Right-to-left order -> visual left-to-right: [Preview] [Full | Compact | Split]
                if allow_split && !in_single_md_preview {
                    let (split_fill, split_ink) = if self.split {
                        (active_fill, active_ink)
                    } else {
                        (Color32::TRANSPARENT, inactive_ink)
                    };
                    let split_lbl = if self.split {
                        design::semibold("Split", 11.0_f32).color(split_ink)
                    } else {
                        design::medium("Split", 11.0_f32).color(split_ink)
                    };
                    if ui
                        .add(
                            egui::Button::new(split_lbl)
                                .fill(split_fill)
                                .stroke(Stroke::NONE)
                                .corner_radius(CornerRadius::same(8))
                                .min_size(egui::vec2(0.0_f32, 18.0_f32))
                                .wrap_mode(egui::TextWrapMode::Extend),
                        )
                        .on_hover_text(if self.split {
                            "Switch to unified diff"
                        } else {
                            "Switch to side-by-side split diff"
                        })
                        .clicked()
                    {
                        next_split = !self.split;
                    }

                    let (sep_rect, _) =
                        ui.allocate_exact_size(egui::vec2(3.0_f32, 12.0_f32), egui::Sense::hover());
                    ui.painter().line_segment(
                        [
                            egui::pos2(sep_rect.center().x, sep_rect.top()),
                            egui::pos2(sep_rect.center().x, sep_rect.bottom()),
                        ],
                        Stroke::new(1.0_f32, p.hairline),
                    );
                }

                let (comp_fill, comp_ink) = if self.compact {
                    (active_fill, active_ink)
                } else {
                    (Color32::TRANSPARENT, inactive_ink)
                };
                let comp_lbl = if self.compact {
                    design::semibold("Compact", 11.0_f32).color(comp_ink)
                } else {
                    design::medium("Compact", 11.0_f32).color(comp_ink)
                };
                if ui
                    .add(
                        egui::Button::new(comp_lbl)
                            .fill(comp_fill)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(8))
                            .min_size(egui::vec2(0.0_f32, 18.0_f32))
                            .wrap_mode(egui::TextWrapMode::Extend),
                    )
                    .on_hover_text("Collapse unchanged context lines")
                    .clicked()
                {
                    next_compact = true;
                }

                let (full_fill, full_ink) = if !self.compact {
                    (active_fill, active_ink)
                } else {
                    (Color32::TRANSPARENT, inactive_ink)
                };
                let full_lbl = if !self.compact {
                    design::semibold("Full", 11.0_f32).color(full_ink)
                } else {
                    design::medium("Full", 11.0_f32).color(full_ink)
                };
                if ui
                    .add(
                        egui::Button::new(full_lbl)
                            .fill(full_fill)
                            .stroke(Stroke::NONE)
                            .corner_radius(CornerRadius::same(8))
                            .min_size(egui::vec2(0.0_f32, 18.0_f32))
                            .wrap_mode(egui::TextWrapMode::Extend),
                    )
                    .on_hover_text("Show full hunk context")
                    .clicked()
                {
                    next_compact = false;
                }

                if single_md_no_hdr {
                    let (sep_rect, _) =
                        ui.allocate_exact_size(egui::vec2(3.0_f32, 12.0_f32), egui::Sense::hover());
                    ui.painter().line_segment(
                        [
                            egui::pos2(sep_rect.center().x, sep_rect.top()),
                            egui::pos2(sep_rect.center().x, sep_rect.bottom()),
                        ],
                        Stroke::new(1.0_f32, p.hairline),
                    );

                    let (pv_fill, pv_ink) = if single_md_preview {
                        (active_fill, active_ink)
                    } else {
                        (Color32::TRANSPARENT, inactive_ink)
                    };
                    let pv_lbl = if single_md_preview {
                        design::semibold("Preview", 11.0_f32).color(pv_ink)
                    } else {
                        design::medium("Preview", 11.0_f32).color(pv_ink)
                    };
                    if ui
                        .add(
                            egui::Button::new(pv_lbl)
                                .fill(pv_fill)
                                .stroke(Stroke::NONE)
                                .corner_radius(CornerRadius::same(8))
                                .min_size(egui::vec2(0.0_f32, 18.0_f32))
                                .wrap_mode(egui::TextWrapMode::Extend),
                        )
                        .on_hover_text("Toggle rendered Markdown diff preview")
                        .clicked()
                    {
                        toggle_md_preview = true;
                    }
                }
            });

        if next_compact != self.compact {
            self.set_compact(next_compact);
        }
        if next_split != self.split {
            self.set_split(next_split);
        }
        if toggle_md_preview {
            if !self.md_preview_files.remove(&0) {
                self.md_preview_files.insert(0);
            }
        }
    }

    fn render_virtualized_body(&mut self, ui: &mut Ui, p: theme::Palette, dark: bool) {
        let mono_font = FontId::monospace(theme::MONO_TEXT);
        let small_mono = FontId::monospace(12.0_f32);
        let active_key = if self.query.is_empty() {
            0
        } else {
            self.active_match
        };
        let (char_w, glyph_h) =
            self.render_cache
                .sync_frame(ui, &mono_font, dark, self.query_rev, active_key);
        let row_h = (ui
            .text_style_height(&egui::TextStyle::Monospace)
            .max(glyph_h)
            .max(17.0_f32)
            + 4.0_f32)
            .round();
        let avail_w = ui.available_width().max(180.0_f32);
        let effective_split = self.split && avail_w >= 680.0_f32;

        let mut metrics = DiffRenderMetrics::new(
            &self.parsed,
            self.max_display_cells,
            self.max_code_cells,
            self.render_cache.observed_max_text_w,
            self.render_cache.observed_split_text_w,
            self.render_cache.observed_split_half_text_w,
            avail_w,
            char_w,
            row_h,
            effective_split,
            self.wrap,
            p,
            dark,
        );
        self.split_scroll_x = self.split_scroll_x.clamp(0.0_f32, metrics.max_split_scroll);
        metrics.split_scroll_x = self.split_scroll_x;

        let target_wrap_cols = if self.wrap { metrics.wrap_cols } else { 0 };
        if effective_split != self.built_split || target_wrap_cols != self.built_wrap_cols {
            self.rebuild_display_rows(effective_split, target_wrap_cols);
            self.recompute_matches();
        }

        if self.display_rows.is_empty() {
            ui.add_space(12.0_f32);
            ui.centered_and_justified(|ui| {
                ui.label(RichText::new("No diff hunks to display.").color(p.muted));
            });
            return;
        }

        let show_split_hbar = !self.wrap && effective_split && metrics.max_split_scroll > 0.5_f32;
        let split_hbar_h = if show_split_hbar { 14.0_f32 } else { 0.0_f32 };

        let rows_id = egui::Id::new((
            &self.id_salt,
            "diff-rows",
            self.compact,
            effective_split,
            self.wrap,
            self.display_rows.len(),
        ));
        let mut scroll = if self.wrap || effective_split {
            egui::ScrollArea::vertical()
        } else {
            egui::ScrollArea::both()
        }
        .id_salt(rows_id)
        .auto_shrink([false, false]);
        if show_split_hbar && ui.available_height().is_finite() {
            scroll = scroll.max_height((ui.available_height() - split_hbar_h).max(60.0_f32));
        }
        if let Some(target_row) = self.pending_scroll_row.take() {
            let offset = (target_row.saturating_sub(2) as f32) * row_h;
            scroll = scroll.vertical_scroll_offset(offset);
        }

        let mut toggle_file: Option<usize> = None;
        let mut set_md_preview: Option<(usize, bool)> = None;
        let total_rows = self.display_rows.len();
        let top_right_inset = shell::hud_safe_zones(ui.ctx()).top_right_inset;
        let mut cache = std::mem::take(&mut self.render_cache);
        let prev_unified_w = cache.observed_max_text_w;
        let prev_split_w = cache.observed_split_text_w;
        let prev_half_w = cache.observed_split_half_text_w;

        let scroll_inner_rect = ui
            .scope(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0_f32;
                let out = scroll.show_rows(ui, row_h, total_rows, |ui, row_range| {
                    let viewport_w = ui.available_width().max(180.0_f32);
                    let row_w = if self.wrap || effective_split {
                        viewport_w
                    } else {
                        viewport_w.max(metrics.desired_content_w)
                    };
                    if !self.wrap && !effective_split && metrics.desired_content_w > viewport_w {
                        ui.set_min_width(row_w);
                    }
                    for row_idx in row_range {
                        let row = &self.display_rows[row_idx];
                        let row_matches = self
                            .matches_by_row
                            .get(&row_idx)
                            .cloned()
                            .unwrap_or(0..0);
                        let has_active_match = !row_matches.is_empty()
                            && row_matches.contains(&self.active_match);

                        self.paint_display_row(
                            ui,
                            row,
                            row_w,
                            &metrics,
                            &mono_font,
                            &small_mono,
                            row_matches,
                            has_active_match,
                            top_right_inset,
                            p,
                            dark,
                            &mut cache,
                            &mut toggle_file,
                            &mut set_md_preview,
                        );
                    }
                });
                out.inner_rect
            })
            .inner;

        let metrics_grew = cache.should_repaint_for_width_convergence(
            ui.ctx(),
            avail_w,
            effective_split,
            self.wrap,
            false,
            prev_unified_w,
            prev_split_w,
            prev_half_w,
        );
        self.render_cache = cache;
        if metrics_grew {
            ui.ctx().request_repaint();
        }

        if show_split_hbar {
            if ui.rect_contains_pointer(scroll_inner_rect) {
                let dx = ui.input(|i| i.smooth_scroll_delta.x);
                if dx.abs() > 0.01_f32 {
                    self.split_scroll_x =
                        (self.split_scroll_x - dx).clamp(0.0_f32, metrics.max_split_scroll);
                }
            }
            let hbar_id = ui.id().with((&self.id_salt, "split-hbar"));
            paint_split_h_scrollbar(ui, hbar_id, &mut self.split_scroll_x, &metrics, p);
        }

        if let Some(file_idx) = toggle_file {
            if !self.collapsed_files.remove(&file_idx) {
                self.collapsed_files.insert(file_idx);
            }
            self.rebuild_display_rows(effective_split, target_wrap_cols);
            self.recompute_matches();
        }
        if let Some((file_idx, enable)) = set_md_preview {
            if enable {
                self.md_preview_files.insert(file_idx);
                self.collapsed_files.remove(&file_idx);
            } else {
                self.md_preview_files.remove(&file_idx);
            }
        }
    }

    /// Mixed/Markdown Preview body used when one or more Markdown files are toggled
    /// into rendered `Preview` mode (renders `.md` diffs cleanly via `document::markdown`
    /// while rendering non-preview files with full syntax/word-diff hunk rows).
    fn render_preview_mixed_body(&mut self, ui: &mut Ui, p: theme::Palette, dark: bool) {
        let mono_font = FontId::monospace(theme::MONO_TEXT);
        let small_mono = FontId::monospace(12.0_f32);
        let active_key = if self.query.is_empty() {
            0
        } else {
            self.active_match
        };
        let (char_w, glyph_h) =
            self.render_cache
                .sync_frame(ui, &mono_font, dark, self.query_rev, active_key);
        let row_h = (ui
            .text_style_height(&egui::TextStyle::Monospace)
            .max(glyph_h)
            .max(17.0_f32)
            + 4.0_f32)
            .round();
        let avail_w = ui.available_width().max(180.0_f32);
        let effective_split = self.split && avail_w >= 680.0_f32;
        let mut metrics = DiffRenderMetrics::new(
            &self.parsed,
            self.max_display_cells,
            self.max_code_cells,
            self.render_cache.observed_max_text_w,
            self.render_cache.observed_split_text_w,
            self.render_cache.observed_split_half_text_w,
            avail_w,
            char_w,
            row_h,
            effective_split,
            self.wrap,
            p,
            dark,
        );
        self.split_scroll_x = self.split_scroll_x.clamp(0.0_f32, metrics.max_split_scroll);
        metrics.split_scroll_x = self.split_scroll_x;
        let top_right_inset = shell::hud_safe_zones(ui.ctx()).top_right_inset;
        let hide_single_header = !self.show_single_file_header && self.parsed.files.len() == 1;
        let target_wrap_cols = if self.wrap { metrics.wrap_cols } else { 0 };
        let hunk_cache_key = (self.compact, effective_split, target_wrap_cols);
        if self.preview_hunk_cache_key != Some(hunk_cache_key) {
            self.preview_hunk_cache.clear();
            self.preview_hunk_cache_key = Some(hunk_cache_key);
        }
        let wrap_opt = if self.wrap {
            Some(metrics.wrap_cols)
        } else {
            None
        };
        let mut has_hunk_files = false;
        for file_idx in 0..self.parsed.files.len() {
            if (!hide_single_header && self.collapsed_files.contains(&file_idx))
                || self.md_preview_files.contains(&file_idx)
            {
                continue;
            }
            has_hunk_files = true;
            let file = &self.parsed.files[file_idx];
            for (hunk_idx, hunk) in file.hunks.iter().enumerate() {
                self.preview_hunk_cache
                    .entry((file_idx, hunk_idx))
                    .or_insert_with(|| {
                        build_hunk_display_rows(
                            file_idx,
                            hunk_idx,
                            hunk,
                            self.compact,
                            effective_split,
                            wrap_opt,
                        )
                    });
            }
        }

        let mut toggle_file: Option<usize> = None;
        let mut set_md_preview: Option<(usize, bool)> = None;
        let mut cache = std::mem::take(&mut self.render_cache);
        let prev_unified_w = cache.observed_max_text_w;
        let prev_split_w = cache.observed_split_text_w;
        let prev_half_w = cache.observed_split_half_text_w;

        let unified_hscroll = has_hunk_files && !self.wrap && !effective_split;
        let show_split_hbar =
            has_hunk_files && !self.wrap && effective_split && metrics.max_split_scroll > 0.5_f32;
        let split_hbar_h = if show_split_hbar { 14.0_f32 } else { 0.0_f32 };

        let scroll_id = egui::Id::new((
            &self.id_salt,
            "diff-md-preview-body",
            self.compact,
            effective_split,
            self.wrap,
        ));
        let mut scroll = if unified_hscroll {
            egui::ScrollArea::both()
        } else {
            egui::ScrollArea::vertical()
        }
        .id_salt(scroll_id)
        .auto_shrink([false, false]);
        if show_split_hbar && ui.available_height().is_finite() {
            scroll = scroll.max_height((ui.available_height() - split_hbar_h).max(60.0_f32));
        }
        let scroll_out = scroll.show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0_f32;
            let viewport_w = ui.available_width().max(180.0_f32);
            let row_w = if unified_hscroll {
                viewport_w.max(metrics.desired_content_w)
            } else {
                viewport_w
            };
            if unified_hscroll && metrics.desired_content_w > viewport_w {
                ui.set_min_width(row_w);
            }

                if !self.compact && !self.parsed.preamble.is_empty() {
                    if self.parsed.preamble.iter().any(|l| !l.trim().is_empty()) {
                        for idx in 0..self.parsed.preamble.len() {
                            self.paint_display_row(
                                ui,
                                &DisplayRow::Preamble(idx),
                                row_w,
                                &metrics,
                                &mono_font,
                                &small_mono,
                                0..0,
                                false,
                                top_right_inset,
                                p,
                                dark,
                                &mut cache,
                                &mut toggle_file,
                                &mut set_md_preview,
                            );
                        }
                        ui.add_space(6.0_f32);
                    }
                }

                for file_idx in 0..self.parsed.files.len() {
                    if !hide_single_header {
                        self.paint_display_row(
                            ui,
                            &DisplayRow::FileHeader { file_idx },
                            row_w,
                            &metrics,
                            &mono_font,
                            &small_mono,
                            0..0,
                            false,
                            top_right_inset,
                            p,
                            dark,
                            &mut cache,
                            &mut toggle_file,
                            &mut set_md_preview,
                        );
                        if self.collapsed_files.contains(&file_idx) {
                            ui.add_space(6.0_f32);
                            continue;
                        }
                    }

                    if self.md_preview_files.contains(&file_idx) {
                        ui.add_space(6.0_f32);
                        let file = &self.parsed.files[file_idx];
                        render_markdown_diff_preview(
                            ui,
                            file,
                            self.compact,
                            metrics.card_pad_x,
                            &metrics,
                            &small_mono,
                            p,
                            dark,
                        );
                        ui.add_space(10.0_f32);
                    } else {
                        let file = &self.parsed.files[file_idx];
                        if !self.compact || file.hunks.is_empty() {
                            for meta_idx in 0..file.meta_lines.len() {
                                self.paint_display_row(
                                    ui,
                                    &DisplayRow::FileMeta { file_idx, meta_idx },
                                    row_w,
                                    &metrics,
                                    &mono_font,
                                    &small_mono,
                                    0..0,
                                    false,
                                    top_right_inset,
                                    p,
                                    dark,
                                    &mut cache,
                                    &mut toggle_file,
                                    &mut set_md_preview,
                                );
                            }
                        }
                        for hunk_idx in 0..file.hunks.len() {
                            self.paint_display_row(
                                ui,
                                &DisplayRow::HunkHeader { file_idx, hunk_idx },
                                row_w,
                                &metrics,
                                &mono_font,
                                &small_mono,
                                0..0,
                                false,
                                top_right_inset,
                                p,
                                dark,
                                &mut cache,
                                &mut toggle_file,
                                &mut set_md_preview,
                            );
                            if let Some(rows) = self.preview_hunk_cache.get(&(file_idx, hunk_idx)) {
                                for row in rows {
                                    self.paint_display_row(
                                        ui,
                                        row,
                                        row_w,
                                        &metrics,
                                        &mono_font,
                                        &small_mono,
                                        0..0,
                                        false,
                                        top_right_inset,
                                        p,
                                        dark,
                                        &mut cache,
                                        &mut toggle_file,
                                        &mut set_md_preview,
                                    );
                                }
                            }
                            ui.add_space(8.0_f32);
                        }
                    }
                }
            });

        let metrics_grew = cache.should_repaint_for_width_convergence(
            ui.ctx(),
            avail_w,
            effective_split,
            self.wrap,
            true,
            prev_unified_w,
            prev_split_w,
            prev_half_w,
        );
        self.render_cache = cache;
        if metrics_grew {
            ui.ctx().request_repaint();
        }

        if show_split_hbar {
            if ui.rect_contains_pointer(scroll_out.inner_rect) {
                let dx = ui.input(|i| i.smooth_scroll_delta.x);
                if dx.abs() > 0.01_f32 {
                    self.split_scroll_x =
                        (self.split_scroll_x - dx).clamp(0.0_f32, metrics.max_split_scroll);
                }
            }
            let hbar_id = ui.id().with((&self.id_salt, "preview-split-hbar"));
            paint_split_h_scrollbar(ui, hbar_id, &mut self.split_scroll_x, &metrics, p);
        }

        if let Some(file_idx) = toggle_file {
            if !self.collapsed_files.remove(&file_idx) {
                self.collapsed_files.insert(file_idx);
            }
            self.rebuild_display_rows(effective_split, target_wrap_cols);
            self.recompute_matches();
        }
        if let Some((file_idx, enable)) = set_md_preview {
            if enable {
                self.md_preview_files.insert(file_idx);
                self.collapsed_files.remove(&file_idx);
            } else {
                self.md_preview_files.remove(&file_idx);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_display_row(
        &self,
        ui: &mut Ui,
        row: &DisplayRow,
        row_w: f32,
        m: &DiffRenderMetrics,
        mono_font: &FontId,
        small_mono: &FontId,
        row_matches: Range<usize>,
        has_active_match: bool,
        top_right_inset: f32,
        p: theme::Palette,
        dark: bool,
        cache: &mut DiffRenderCache,
        toggle_file: &mut Option<usize>,
        set_md_preview: &mut Option<(usize, bool)>,
    ) {
        let row_h = m.row_h;
        let card_pad_x = m.card_pad_x;

        match row {
            DisplayRow::Spacer => {
                let _ = ui.allocate_exact_size(egui::vec2(row_w, row_h), egui::Sense::hover());
            }
            DisplayRow::Preamble(idx) => {
                let line_text = self
                    .parsed
                    .preamble
                    .get(*idx)
                    .map(String::as_str)
                    .unwrap_or("");
                ui.allocate_ui_with_layout(
                    egui::vec2(row_w, row_h),
                    egui::Layout::left_to_right(Align::Center),
                    |ui| {
                        let outer = ui.max_rect();
                        ui.add_space(card_pad_x + 8.0_f32);
                        let job = build_highlighted_job(
                            line_text,
                            small_mono.clone(),
                            p.ink_on(p.muted, p.canvas),
                            false,
                            &self.matches[row_matches.clone()],
                            row_matches.start,
                            self.active_match,
                            p,
                            dark,
                        );
                        let galley = ui.fonts_mut(|f| f.layout_job(job));
                        if !self.wrap && !m.effective_split {
                            let adj_w = (galley.size().x - m.gutter_total_w + 2.0_f32).max(0.0_f32);
                            cache.observed_max_text_w = cache.observed_max_text_w.max(adj_w);
                        }
                        ui.add(
                            egui::Label::new(galley)
                                .wrap_mode(egui::TextWrapMode::Extend)
                                .selectable(true),
                        );
                        ui.expand_to_include_rect(outer);
                    },
                );
            }
            DisplayRow::FileHeader { file_idx } => {
                let file = &self.parsed.files[*file_idx];
                let fmt = self.file_formats[*file_idx];
                let collapsed = self.collapsed_files.contains(file_idx);
                let in_preview = self.md_preview_files.contains(file_idx);
                let (outer_rect, _) =
                    ui.allocate_exact_size(egui::vec2(row_w, row_h), egui::Sense::hover());
                let card_rect = Rect::from_min_max(
                    egui::pos2(outer_rect.left() + card_pad_x, outer_rect.top()),
                    egui::pos2(
                        (outer_rect.right() - card_pad_x)
                            .max(outer_rect.left() + card_pad_x + 40.0_f32),
                        outer_rect.bottom(),
                    ),
                );
                let cy = card_rect.center().y;

                // Right-aligned controls & diffstat: reserve space on hosted single-file
                // diffs for the floating pill (when Find is open, Find and controls live in
                // the dedicated top clearance band above the scroll area).
                let right_reserve = if !self.show_toolbar && self.parsed.files.len() == 1 {
                    if top_right_inset > 0.0_f32 {
                        10.0_f32
                    } else if card_rect.width() >= 680.0_f32 {
                        184.0_f32
                    } else {
                        132.0_f32
                    }
                } else {
                    10.0_f32
                };
                let mut rx = card_rect.right() - right_reserve;

                // Partition interactive hit targets BEFORE painting so `Preview`, `Hunks`,
                // and file collapse are distinct accessible widgets separated by an 8px
                // non-interactive gutter (misclicking near Preview|Hunks never collapses).
                let show_md_toggle = fmt.is_markdown && rx > card_rect.left() + 240.0_f32;
                let md_pill_rect = if show_md_toggle {
                    let pill_w = 112.0_f32;
                    let pill_h = (card_rect.height() - 2.0_f32).clamp(16.0_f32, 20.0_f32);
                    let pill_r = Rect::from_min_size(
                        egui::pos2(rx - pill_w, cy - pill_h * 0.5_f32),
                        egui::vec2(pill_w, pill_h),
                    );
                    rx = pill_r.left() - 10.0_f32;
                    Some(pill_r)
                } else {
                    None
                };

                let collapse_right = md_pill_rect
                    .map(|pr| (pr.left() - 8.0_f32).max(card_rect.left() + 40.0_f32))
                    .unwrap_or_else(|| {
                        (card_rect.right() - right_reserve).max(card_rect.left() + 40.0_f32)
                    });
                let collapse_rect = Rect::from_min_max(
                    card_rect.min,
                    egui::pos2(collapse_right, card_rect.bottom()),
                );
                let collapse_resp = ui.interact(
                    collapse_rect,
                    ui.id().with((&self.id_salt, "file-collapse", *file_idx)),
                    egui::Sense::click(),
                );
                collapse_resp.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::Button,
                        true,
                        !collapsed,
                        format!(
                            "{} {}",
                            if collapsed { "Expand" } else { "Collapse" },
                            file.display_path
                        ),
                    )
                });
                if collapse_resp.clicked() {
                    *toggle_file = Some(*file_idx);
                }

                let fill = if collapse_resp.hovered() {
                    p.hover
                } else {
                    p.header
                };
                ui.painter().rect_filled(card_rect, CornerRadius::ZERO, fill);
                let hdr_rule = Stroke::new(1.0_f32, p.hairline);
                if *file_idx > 0 || !self.parsed.preamble.is_empty() {
                    ui.painter().line_segment(
                        [
                            egui::pos2(card_rect.left(), card_rect.top() + 0.5_f32),
                            egui::pos2(card_rect.right(), card_rect.top() + 0.5_f32),
                        ],
                        hdr_rule,
                    );
                }
                if collapsed
                    || in_preview
                    || file.hunks.is_empty()
                    || (!self.compact && !file.meta_lines.is_empty())
                {
                    ui.painter().line_segment(
                        [
                            egui::pos2(card_rect.left(), card_rect.bottom() - 0.5_f32),
                            egui::pos2(card_rect.right(), card_rect.bottom() - 0.5_f32),
                        ],
                        hdr_rule,
                    );
                }
                let collapse_resp =
                    collapse_resp.on_hover_cursor(egui::CursorIcon::PointingHand);

                let mut x = card_rect.left() + 8.0_f32;
                let arrow = if collapsed { "▸" } else { "▾" };
                ui.painter().text(
                    egui::pos2(x, cy),
                    egui::Align2::LEFT_CENTER,
                    arrow,
                    small_mono.clone(),
                    p.ink_on(p.muted, fill),
                );
                x += 14.0_f32;

                let st_seed = status_color(file.status, p);
                let st_fill = st_seed.gamma_multiply(if dark { 0.20 } else { 0.14 });
                let st_ink = p.ink_on(st_seed, st_fill);
                let badge_rect = Rect::from_min_size(
                    egui::pos2(x, cy - 7.5_f32),
                    egui::vec2(30.0_f32, 15.0_f32),
                );
                ui.painter()
                    .rect_filled(badge_rect, CornerRadius::same(3), st_fill);
                ui.painter().text(
                    badge_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    file.status.badge(),
                    FontId::new(9.5_f32, theme::font_mono_bold()),
                    st_ink,
                );
                x += 36.0_f32;

                // Subtle probed format tag (e.g., MD, RS, JSON, CSV)
                if fmt.tag != "FILE" && fmt.tag != "TXT" {
                    let tag_fill = fmt.color.gamma_multiply(if dark { 0.18 } else { 0.13 });
                    let tag_ink = p.ink_on(fmt.color, tag_fill);
                    let tag_g = ui.painter().layout_no_wrap(
                        fmt.tag.to_owned(),
                        FontId::new(9.5_f32, theme::font_mono_bold()),
                        tag_ink,
                    );
                    let tag_w = (tag_g.size().x + 8.0_f32).max(24.0_f32);
                    let tag_r = Rect::from_min_size(
                        egui::pos2(x, cy - 7.5_f32),
                        egui::vec2(tag_w, 15.0_f32),
                    );
                    ui.painter()
                        .rect_filled(tag_r, CornerRadius::same(3), tag_fill);
                    ui.painter().galley(
                        egui::pos2(
                            tag_r.center().x - tag_g.size().x * 0.5_f32,
                            tag_r.center().y - tag_g.size().y * 0.5_f32,
                        ),
                        tag_g,
                        tag_ink,
                    );
                    x += tag_w + 6.0_f32;
                }

                // Segmented `[Preview | Hunks]` controls on Markdown file cards —
                // two separate interactive widgets so each half is independently clickable
                // and idempotent.
                if let Some(pill_r) = md_pill_rect {
                    let mid_x = (pill_r.left() + pill_r.width() * 0.52_f32).round();
                    let preview_hit = Rect::from_min_max(
                        pill_r.min,
                        egui::pos2(mid_x, pill_r.bottom()),
                    );
                    let hunks_hit = Rect::from_min_max(
                        egui::pos2(mid_x, pill_r.top()),
                        pill_r.max,
                    );
                    let prev_resp = ui.interact(
                        preview_hit,
                        ui.id().with((&self.id_salt, "md-preview-btn", *file_idx)),
                        egui::Sense::click(),
                    );
                    prev_resp.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::WidgetType::Button,
                            true,
                            in_preview,
                            format!("Preview {}", file.display_path),
                        )
                    });
                    if prev_resp.clicked() && !in_preview {
                        *set_md_preview = Some((*file_idx, true));
                    }

                    let hunks_resp = ui.interact(
                        hunks_hit,
                        ui.id().with((&self.id_salt, "md-hunks-btn", *file_idx)),
                        egui::Sense::click(),
                    );
                    hunks_resp.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::WidgetType::Button,
                            true,
                            !in_preview,
                            format!("Hunks {}", file.display_path),
                        )
                    });
                    if hunks_resp.clicked() && in_preview {
                        *set_md_preview = Some((*file_idx, false));
                    }

                    let pill_bg = if prev_resp.hovered() || hunks_resp.hovered() {
                        p.panel
                    } else {
                        p.plinth
                    };
                    ui.painter()
                        .rect_filled(pill_r, CornerRadius::same(8), pill_bg);
                    ui.painter().rect_stroke(
                        pill_r,
                        CornerRadius::same(8),
                        Stroke::new(0.8_f32, p.border),
                        egui::StrokeKind::Inside,
                    );

                    let left_seg = Rect::from_min_max(
                        pill_r.min + egui::vec2(1.5_f32, 1.5_f32),
                        egui::pos2(mid_x, pill_r.bottom() - 1.5_f32),
                    );
                    let right_seg = Rect::from_min_max(
                        egui::pos2(mid_x, pill_r.top() + 1.5_f32),
                        pill_r.max - egui::vec2(1.5_f32, 1.5_f32),
                    );
                    let act_fill = p
                        .accent
                        .gamma_multiply(if dark { 0.26_f32 } else { 0.18_f32 });
                    let act_ink = p.ink_on(p.accent, act_fill);
                    let off_ink = p.ink_on(p.muted, pill_bg);

                    let left_ink = if in_preview {
                        ui.painter()
                            .rect_filled(left_seg, CornerRadius::same(6), act_fill);
                        act_ink
                    } else if prev_resp.hovered() {
                        ui.painter()
                            .rect_filled(left_seg, CornerRadius::same(6), p.hover);
                        p.ink_on(p.text, p.hover)
                    } else {
                        off_ink
                    };
                    let right_ink = if !in_preview {
                        ui.painter()
                            .rect_filled(right_seg, CornerRadius::same(6), act_fill);
                        act_ink
                    } else if hunks_resp.hovered() {
                        ui.painter()
                            .rect_filled(right_seg, CornerRadius::same(6), p.hover);
                        p.ink_on(p.text, p.hover)
                    } else {
                        off_ink
                    };

                    ui.painter().text(
                        left_seg.center(),
                        egui::Align2::CENTER_CENTER,
                        "Preview",
                        FontId::new(
                            10.0_f32,
                            if in_preview {
                                theme::font_semibold()
                            } else {
                                theme::font_medium()
                            },
                        ),
                        left_ink,
                    );
                    ui.painter().text(
                        right_seg.center(),
                        egui::Align2::CENTER_CENTER,
                        "Hunks",
                        FontId::new(
                            10.0_f32,
                            if !in_preview {
                                theme::font_semibold()
                            } else {
                                theme::font_medium()
                            },
                        ),
                        right_ink,
                    );

                    prev_resp
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Rendered Markdown diff preview");
                    hunks_resp
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Raw unified/split diff hunks");
                }

                // Diffstat (+N / -M + optional 5-block visual bar). Skip when the top summary
                // toolbar already displays identical totals for a single-file diff.
                let single_redundant = self.show_toolbar && self.parsed.files.len() == 1;
                let show_diffstat = !single_redundant && rx > x + 130.0_f32;
                let show_bar = show_diffstat && rx > x + 220.0_f32;
                let total_chg = file.added.saturating_add(file.removed);
                if show_bar && total_chg > 0 {
                    let blocks = 5_usize;
                    let mut add_blocks = (file
                        .added
                        .saturating_mul(blocks)
                        .saturating_add(total_chg / 2)
                        / total_chg)
                        .min(blocks);
                    if file.added > 0 && add_blocks == 0 {
                        add_blocks = 1;
                    }
                    if file.removed > 0 && add_blocks == blocks {
                        add_blocks = blocks.saturating_sub(1);
                    }
                    let del_blocks = blocks.saturating_sub(add_blocks);
                    let block_w = 5.0_f32;
                    let gap = 1.5_f32;
                    let bar_w = (blocks as f32) * (block_w + gap);
                    rx -= bar_w;
                    for b in 0..blocks {
                        let bx = rx + (b as f32) * (block_w + gap);
                        let b_col = if b < add_blocks {
                            p.ink_on(theme::GREEN, fill)
                        } else if b < add_blocks + del_blocks {
                            p.ink_on(CORAL, fill)
                        } else {
                            p.hairline
                        };
                        ui.painter().rect_filled(
                            Rect::from_min_size(
                                egui::pos2(bx, cy - 3.5_f32),
                                egui::vec2(block_w, 7.0_f32),
                            ),
                            CornerRadius::same(1),
                            b_col,
                        );
                    }
                    rx -= 8.0_f32;
                }
                if show_diffstat && file.removed > 0 {
                    let del_s = format!("−{}", file.removed);
                    let g = ui.painter().layout_no_wrap(
                        del_s,
                        FontId::new(12.0_f32, theme::font_mono_bold()),
                        p.ink_on(CORAL, fill),
                    );
                    rx -= g.size().x;
                    ui.painter().galley(
                        egui::pos2(rx, cy - g.size().y * 0.5_f32),
                        g,
                        p.ink_on(CORAL, fill),
                    );
                    rx -= 7.0_f32;
                }
                if show_diffstat && file.added > 0 {
                    let add_s = format!("+{}", file.added);
                    let g = ui.painter().layout_no_wrap(
                        add_s,
                        FontId::new(12.0_f32, theme::font_mono_bold()),
                        p.ink_on(theme::GREEN, fill),
                    );
                    rx -= g.size().x;
                    ui.painter().galley(
                        egui::pos2(rx, cy - g.size().y * 0.5_f32),
                        g,
                        p.ink_on(theme::GREEN, fill),
                    );
                    rx -= 8.0_f32;
                }

                // Path middle-elided cleanly before right controls (preserving .ext)
                let path_max_w = (rx - x - 4.0_f32).max(24.0_f32);
                let path_clip = Rect::from_min_max(
                    egui::pos2(x, card_rect.top()),
                    egui::pos2(rx.max(x + 20.0_f32), card_rect.bottom()),
                )
                .intersect(ui.clip_rect());
                let path_font = FontId::new(13.0_f32, theme::font_mono_bold());
                let (display_path, was_elided) = if row_matches.is_empty() {
                    let fitted = theme::elide_filename_to_width(
                        ui,
                        &file.display_path,
                        path_max_w,
                        |s| RichText::new(s).font(path_font.clone()),
                    );
                    let elided = fitted.as_ref() != file.display_path.as_str();
                    (fitted, elided)
                } else {
                    (std::borrow::Cow::Borrowed(file.display_path.as_str()), false)
                };
                let path_job = build_highlighted_job(
                    display_path.as_ref(),
                    path_font,
                    p.ink_on(p.text, fill),
                    false,
                    &self.matches[row_matches.clone()],
                    row_matches.start,
                    self.active_match,
                    p,
                    dark,
                );
                let galley = ui.fonts_mut(|f| f.layout_job(path_job));
                ui.painter().with_clip_rect(path_clip).galley(
                    egui::pos2(x, cy - galley.size().y * 0.5_f32),
                    galley,
                    p.text,
                );
                if was_elided {
                    collapse_resp.on_hover_text(&file.display_path);
                }
            }
            DisplayRow::FileMeta { file_idx, meta_idx } => {
                let text = self
                    .parsed
                    .files
                    .get(*file_idx)
                    .and_then(|f| f.meta_lines.get(*meta_idx))
                    .map(String::as_str)
                    .unwrap_or("");
                ui.allocate_ui_with_layout(
                    egui::vec2(row_w, row_h),
                    egui::Layout::left_to_right(Align::Center),
                    |ui| {
                        let outer = ui.max_rect();
                        ui.add_space(card_pad_x + 12.0_f32);
                        let job = build_highlighted_job(
                            text,
                            small_mono.clone(),
                            p.ink_on(p.muted, p.canvas),
                            true,
                            &self.matches[row_matches.clone()],
                            row_matches.start,
                            self.active_match,
                            p,
                            dark,
                        );
                        let galley = ui.fonts_mut(|f| f.layout_job(job));
                        if !self.wrap && !m.effective_split {
                            let adj_w = (galley.size().x - m.gutter_total_w + 6.0_f32).max(0.0_f32);
                            cache.observed_max_text_w = cache.observed_max_text_w.max(adj_w);
                        }
                        ui.add(
                            egui::Label::new(galley)
                                .wrap_mode(egui::TextWrapMode::Extend)
                                .selectable(true),
                        );
                        ui.expand_to_include_rect(outer);
                    },
                );
            }
            DisplayRow::HunkHeader { file_idx, hunk_idx } => {
                let hunk = &self.parsed.files[*file_idx].hunks[*hunk_idx];
                let marker_w = if m.effective_split {
                    m.split_gutter_w
                } else {
                    m.gutter_total_w
                };
                ui.allocate_ui_with_layout(
                    egui::vec2(row_w, row_h),
                    egui::Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 0.0_f32;
                        let outer = ui.max_rect();
                        let card_left = outer.left() + card_pad_x;
                        let card_right = (outer.right() - card_pad_x).max(card_left + 80.0_f32);
                        let card_rect = Rect::from_min_max(
                            egui::pos2(card_left, outer.top()),
                            egui::pos2(card_right, outer.bottom()),
                        );
                        ui.painter()
                            .rect_filled(card_rect, CornerRadius::ZERO, m.hunk_bg);
                        let hairline = Stroke::new(1.0_f32, p.hairline);
                        ui.painter().line_segment(
                            [
                                egui::pos2(card_left, card_rect.top() + 0.5_f32),
                                egui::pos2(card_right, card_rect.top() + 0.5_f32),
                            ],
                            hairline,
                        );
                        ui.painter().line_segment(
                            [
                                egui::pos2(card_left, card_rect.bottom() - 0.5_f32),
                                egui::pos2(card_right, card_rect.bottom() - 0.5_f32),
                            ],
                            hairline,
                        );

                        let gutter_right = card_left + marker_w;
                        ui.painter().line_segment(
                            [
                                egui::pos2(gutter_right - 0.5_f32, card_rect.top()),
                                egui::pos2(gutter_right - 0.5_f32, card_rect.bottom()),
                            ],
                            hairline,
                        );
                        ui.painter().text(
                            egui::pos2(card_left + marker_w * 0.5_f32, card_rect.center().y),
                            egui::Align2::CENTER_CENTER,
                            "↕",
                            small_mono.clone(),
                            m.hunk_ctx_ink,
                        );

                        ui.add_space(card_pad_x + marker_w + 8.0_f32);
                        let mut job = build_highlighted_job(
                            &hunk.header,
                            small_mono.clone(),
                            m.hunk_hdr_ink,
                            false,
                            &self.matches[row_matches.clone()],
                            row_matches.start,
                            self.active_match,
                            p,
                            dark,
                        );
                        if !hunk.section_heading.is_empty() {
                            job.append(
                                &format!("  {}", hunk.section_heading),
                                0.0_f32,
                                egui::TextFormat {
                                    font_id: small_mono.clone(),
                                    color: m.hunk_ctx_ink,
                                    italics: true,
                                    ..Default::default()
                                },
                            );
                        }
                        let galley = ui.fonts_mut(|f| f.layout_job(job));
                        if !self.wrap && !m.effective_split {
                            cache.observed_max_text_w =
                                cache.observed_max_text_w.max(galley.size().x + 2.0_f32);
                        }
                        ui.add(
                            egui::Label::new(galley)
                                .wrap_mode(egui::TextWrapMode::Extend)
                                .selectable(true),
                        );
                        ui.expand_to_include_rect(outer);
                    },
                );
            }
            DisplayRow::CollapsedContext {
                count,
                is_last_in_hunk,
            } => {
                let marker_w = if m.effective_split {
                    m.split_gutter_w
                } else {
                    m.gutter_total_w
                };
                ui.allocate_ui_with_layout(
                    egui::vec2(row_w, row_h),
                    egui::Layout::left_to_right(Align::Center),
                    |ui| {
                        let outer = ui.max_rect();
                        let card_left = outer.left() + card_pad_x;
                        let card_right = (outer.right() - card_pad_x).max(card_left + 80.0_f32);
                        let card_rect = Rect::from_min_max(
                            egui::pos2(card_left, outer.top()),
                            egui::pos2(card_right, outer.bottom()),
                        );
                        ui.painter().rect_filled(card_rect, 0, m.meta_row_bg);
                        paint_hunk_card_edges(
                            ui.painter(),
                            card_rect,
                            *is_last_in_hunk,
                            p.hairline,
                        );
                        ui.add_space(card_pad_x + marker_w + 8.0_f32);
                        ui.label(
                            design::italic(
                                format!(
                                    "··· {} unchanged {} ···",
                                    count,
                                    if *count == 1 { "line" } else { "lines" }
                                ),
                                11.5_f32,
                            )
                            .color(m.meta_text_ink),
                        );
                        ui.expand_to_include_rect(outer);
                    },
                );
            }
            DisplayRow::DiffLine {
                file_idx,
                hunk_idx,
                line_idx,
                slice,
                is_first,
                is_last_in_line,
                is_last_in_hunk,
            } => {
                let line = &self.parsed.files[*file_idx].hunks[*hunk_idx].lines[*line_idx];
                let syntax = self.file_formats[*file_idx].syntax;
                let (row_bg, g_bg, g_ink, word_bg, sign_slot, italic) = match line.kind {
                    DiffLineKind::Added => (
                        m.add_row_bg,
                        m.add_gutter_bg,
                        m.add_gutter_ink,
                        Some(m.add_word_bg),
                        Some((0_usize, "+")),
                        false,
                    ),
                    DiffLineKind::Removed => (
                        m.del_row_bg,
                        m.del_gutter_bg,
                        m.del_gutter_ink,
                        Some(m.del_word_bg),
                        Some((1_usize, "−")),
                        false,
                    ),
                    DiffLineKind::Context => (
                        m.ctx_row_bg,
                        m.ctx_gutter_bg,
                        m.ctx_gutter_ink,
                        None,
                        None,
                        false,
                    ),
                    DiffLineKind::Meta => (
                        m.meta_row_bg,
                        m.meta_row_bg,
                        m.meta_text_ink,
                        None,
                        Some((2_usize, "\\")),
                        true,
                    ),
                };

                ui.allocate_ui_with_layout(
                    egui::vec2(row_w, row_h),
                    egui::Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 0.0_f32;
                        let outer = ui.max_rect();
                        let card_left = outer.left() + card_pad_x;
                        let card_right = (outer.right() - card_pad_x).max(card_left + 80.0_f32);
                        let card_rect = Rect::from_min_max(
                            egui::pos2(card_left, outer.top()),
                            egui::pos2(card_right, outer.bottom()),
                        );
                        let x_old_end = card_left + m.old_col_w;
                        let x_new_end = x_old_end + m.new_col_w;
                        let x_sign_end = x_new_end + m.sign_col_w;

                        ui.painter().rect_filled(card_rect, 0, row_bg);
                        ui.painter().rect_filled(
                            Rect::from_min_max(
                                egui::pos2(card_left, card_rect.top()),
                                egui::pos2(x_new_end, card_rect.bottom()),
                            ),
                            0,
                            g_bg,
                        );

                        if has_active_match {
                            ui.painter().rect_filled(
                                Rect::from_min_max(
                                    egui::pos2(card_left + 1.0_f32, card_rect.top()),
                                    egui::pos2(card_left + 4.0_f32, card_rect.bottom()),
                                ),
                                0,
                                p.amber,
                            );
                        }

                        let hairline = Stroke::new(1.0_f32, p.hairline);
                        ui.painter().line_segment(
                            [
                                egui::pos2(x_old_end - 0.5_f32, card_rect.top()),
                                egui::pos2(x_old_end - 0.5_f32, card_rect.bottom()),
                            ],
                            hairline,
                        );
                        ui.painter().line_segment(
                            [
                                egui::pos2(x_new_end - 0.5_f32, card_rect.top()),
                                egui::pos2(x_new_end - 0.5_f32, card_rect.bottom()),
                            ],
                            hairline,
                        );

                        let cy = card_rect.center().y;
                        if *is_first {
                            if let Some(old_n) = line.old_line {
                                let g = cache.gutter_number_galley(ui.painter(), mono_font, old_n);
                                let pos = egui::Align2::RIGHT_CENTER
                                    .anchor_size(egui::pos2(x_old_end - 7.0_f32, cy), g.size())
                                    .min;
                                ui.painter().galley(pos, g, g_ink);
                            }
                            if let Some(new_n) = line.new_line {
                                let g = cache.gutter_number_galley(ui.painter(), mono_font, new_n);
                                let pos = egui::Align2::RIGHT_CENTER
                                    .anchor_size(egui::pos2(x_new_end - 7.0_f32, cy), g.size())
                                    .min;
                                ui.painter().galley(pos, g, g_ink);
                            }
                            if let Some((slot, glyph)) = sign_slot {
                                let g = cache.sign_galley(ui.painter(), mono_font, slot, glyph);
                                let pos = egui::Align2::CENTER_CENTER
                                    .anchor_size(
                                        egui::pos2((x_new_end + x_sign_end) * 0.5_f32, cy),
                                        g.size(),
                                    )
                                    .min;
                                ui.painter().galley(pos, g, g_ink);
                            }
                        } else {
                            let dot_x = if line.new_line.is_some() {
                                x_new_end - 7.0_f32
                            } else {
                                x_old_end - 7.0_f32
                            };
                            let g = cache.sign_galley(ui.painter(), mono_font, 3, "·");
                            let pos = egui::Align2::RIGHT_CENTER
                                .anchor_size(egui::pos2(dot_x, cy), g.size())
                                .min;
                            ui.painter()
                                .galley(pos, g, p.ink_on(p.muted_subtle(), g_bg));
                        }

                        paint_hunk_card_edges(
                            ui.painter(),
                            card_rect,
                            *is_last_in_hunk,
                            p.hairline,
                        );

                        ui.add_space(card_pad_x + m.gutter_total_w + 6.0_f32);
                        let row_key = RowGalleyKey {
                            file_idx: *file_idx,
                            hunk_idx: *hunk_idx,
                            line_idx: *line_idx,
                            slice_start: slice.start,
                            slice_end: slice.end,
                            side: 0,
                            has_match: !row_matches.is_empty(),
                            has_active_match,
                        };
                        let galley = cache.get_or_build_row_galley(ui, row_key, || {
                            let inline_ranges = self
                                .inline_changes
                                .get(&(*file_idx, *hunk_idx, *line_idx))
                                .map(Vec::as_slice)
                                .unwrap_or(&[]);
                            let clipped = clip_display_line(&line.text);
                            let omitted = line.text.len().saturating_sub(clipped.len());
                            build_rich_diff_job(
                                clipped,
                                slice.clone(),
                                syntax,
                                mono_font.clone(),
                                row_bg,
                                word_bg,
                                inline_ranges,
                                &self.matches[row_matches.clone()],
                                row_matches.start,
                                self.active_match,
                                None,
                                italic,
                                *is_last_in_line && omitted > 0,
                                omitted,
                                p,
                                dark,
                            )
                        });
                        if !self.wrap && !m.effective_split {
                            cache.observed_max_text_w =
                                cache.observed_max_text_w.max(galley.size().x);
                        }
                        ui.add(
                            egui::Label::new(galley)
                                .wrap_mode(egui::TextWrapMode::Extend)
                                .selectable(true),
                        );
                        ui.expand_to_include_rect(outer);
                    },
                );
            }
            DisplayRow::SplitPair {
                file_idx,
                hunk_idx,
                left,
                right,
                is_last_in_hunk,
            } => {
                let hunk = &self.parsed.files[*file_idx].hunks[*hunk_idx];
                let syntax = self.file_formats[*file_idx].syntax;

                let (row_rect, _resp) =
                    ui.allocate_exact_size(egui::vec2(row_w, row_h), egui::Sense::hover());
                let card_left = row_rect.left() + card_pad_x;
                let card_right = (row_rect.right() - card_pad_x).max(card_left + 120.0_f32);
                let card_rect = Rect::from_min_max(
                    egui::pos2(card_left, row_rect.top()),
                    egui::pos2(card_right, row_rect.bottom()),
                );
                let mid_x = ((card_left + card_right) * 0.5_f32).floor();
                let left_rect = Rect::from_min_max(
                    card_rect.min,
                    egui::pos2(mid_x, card_rect.bottom()),
                );
                let right_rect = Rect::from_min_max(
                    egui::pos2(mid_x + 1.0_f32, card_rect.top()),
                    card_rect.max,
                );

                // Paint left & right halves cleanly clipped inside their respective columns
                self.paint_split_half(
                    ui,
                    left_rect,
                    *file_idx,
                    *hunk_idx,
                    hunk,
                    left.as_ref(),
                    0,
                    syntax,
                    m,
                    mono_font,
                    &self.matches[row_matches.clone()],
                    row_matches.start,
                    p,
                    dark,
                    cache,
                );
                self.paint_split_half(
                    ui,
                    right_rect,
                    *file_idx,
                    *hunk_idx,
                    hunk,
                    right.as_ref(),
                    1,
                    syntax,
                    m,
                    mono_font,
                    &self.matches[row_matches.clone()],
                    row_matches.start,
                    p,
                    dark,
                    cache,
                );

                // 1px hairline center divider + active search rail + hunk outer edges
                let divider_rect = Rect::from_min_max(
                    egui::pos2(mid_x, card_rect.top()),
                    egui::pos2(mid_x + 1.0_f32, card_rect.bottom()),
                );
                ui.painter().rect_filled(divider_rect, 0, p.hairline);
                if has_active_match {
                    ui.painter().rect_filled(
                        Rect::from_min_max(
                            egui::pos2(card_left + 1.0_f32, card_rect.top()),
                            egui::pos2(card_left + 4.0_f32, card_rect.bottom()),
                        ),
                        0,
                        p.amber,
                    );
                }
                paint_hunk_card_edges(
                    ui.painter(),
                    card_rect,
                    *is_last_in_hunk,
                    p.hairline,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn paint_split_half(
        &self,
        ui: &mut Ui,
        half_rect: Rect,
        file_idx: usize,
        hunk_idx: usize,
        hunk: &DiffHunk,
        half: Option<&SplitHalf>,
        side: u8,
        syntax: DiffSyntaxKind,
        m: &DiffRenderMetrics,
        mono_font: &FontId,
        row_matches: &[DiffMatch],
        first_match_global_idx: usize,
        p: theme::Palette,
        dark: bool,
        cache: &mut DiffRenderCache,
    ) {
        let half_clip = half_rect.intersect(ui.clip_rect());
        let painter = ui.painter().with_clip_rect(half_clip);
        let num_w = if side == 0 { m.old_col_w } else { m.new_col_w };
        let x_num_end = half_rect.left() + num_w;
        let x_sign_end = x_num_end + m.sign_col_w;

        let Some(sh) = half else {
            // Empty filler cell on opposite side of pure addition/deletion
            painter.rect_filled(half_rect, 0, m.empty_split_bg);
            painter.line_segment(
                [
                    egui::pos2(x_num_end - 0.5_f32, half_rect.top()),
                    egui::pos2(x_num_end - 0.5_f32, half_rect.bottom()),
                ],
                Stroke::new(1.0_f32, p.hairline),
            );
            return;
        };

        let line = &hunk.lines[sh.line_idx];
        let (row_bg, g_bg, g_ink, word_bg, sign_slot, italic) = match line.kind {
            DiffLineKind::Added => (
                m.add_row_bg,
                m.add_gutter_bg,
                m.add_gutter_ink,
                Some(m.add_word_bg),
                Some((0_usize, "+")),
                false,
            ),
            DiffLineKind::Removed => (
                m.del_row_bg,
                m.del_gutter_bg,
                m.del_gutter_ink,
                Some(m.del_word_bg),
                Some((1_usize, "−")),
                false,
            ),
            DiffLineKind::Context => (
                m.ctx_row_bg,
                m.ctx_gutter_bg,
                m.ctx_gutter_ink,
                None,
                None,
                false,
            ),
            DiffLineKind::Meta => (
                m.meta_row_bg,
                m.meta_row_bg,
                m.meta_text_ink,
                None,
                Some((2_usize, "\\")),
                true,
            ),
        };

        painter.rect_filled(half_rect, 0, row_bg);
        painter.rect_filled(
            Rect::from_min_max(half_rect.min, egui::pos2(x_num_end, half_rect.bottom())),
            0,
            g_bg,
        );
        painter.line_segment(
            [
                egui::pos2(x_num_end - 0.5_f32, half_rect.top()),
                egui::pos2(x_num_end - 0.5_f32, half_rect.bottom()),
            ],
            Stroke::new(1.0_f32, p.hairline),
        );

        let cy = half_rect.center().y;
        let line_no = if side == 0 {
            line.old_line
        } else {
            line.new_line
        };
        if sh.is_first {
            if let Some(n) = line_no {
                let g = cache.gutter_number_galley(&painter, mono_font, n);
                let pos = egui::Align2::RIGHT_CENTER
                    .anchor_size(egui::pos2(x_num_end - 6.0_f32, cy), g.size())
                    .min;
                painter.galley(pos, g, g_ink);
            }
            if let Some((slot, glyph)) = sign_slot {
                let g = cache.sign_galley(&painter, mono_font, slot, glyph);
                let pos = egui::Align2::CENTER_CENTER
                    .anchor_size(
                        egui::pos2((x_num_end + x_sign_end) * 0.5_f32, cy),
                        g.size(),
                    )
                    .min;
                painter.galley(pos, g, g_ink);
            }
        } else {
            let g = cache.sign_galley(&painter, mono_font, 3, "·");
            let pos = egui::Align2::RIGHT_CENTER
                .anchor_size(egui::pos2(x_num_end - 6.0_f32, cy), g.size())
                .min;
            painter.galley(pos, g, p.ink_on(p.muted_subtle(), g_bg));
        }

        let side_has_match = row_matches.iter().any(|dm| dm.side == side);
        let side_has_active = side_has_match
            && row_matches.iter().enumerate().any(|(i, dm)| {
                first_match_global_idx + i == self.active_match && dm.side == side
            });
        let row_key = RowGalleyKey {
            file_idx,
            hunk_idx,
            line_idx: sh.line_idx,
            slice_start: sh.slice.start,
            slice_end: sh.slice.end,
            side: side + 1,
            has_match: side_has_match,
            has_active_match: side_has_active,
        };
        let galley = cache.get_or_build_row_galley(ui, row_key, || {
            let inline_ranges = self
                .inline_changes
                .get(&(file_idx, hunk_idx, sh.line_idx))
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let clipped = clip_display_line(&line.text);
            let omitted = line.text.len().saturating_sub(clipped.len());
            build_rich_diff_job(
                clipped,
                sh.slice.clone(),
                syntax,
                mono_font.clone(),
                row_bg,
                word_bg,
                inline_ranges,
                row_matches,
                first_match_global_idx,
                self.active_match,
                Some(side),
                italic,
                sh.is_last_in_line && omitted > 0,
                omitted,
                p,
                dark,
            )
        });

        let text_left = x_sign_end + 4.0_f32;
        let text_right = (half_rect.right() - 4.0_f32).max(text_left);
        let text_rect = Rect::from_min_max(
            egui::pos2(text_left, half_rect.top()),
            egui::pos2(text_right, half_rect.bottom()),
        );
        if text_rect.width() > 1.0_f32 {
            if !self.wrap {
                cache.observed_split_text_w = cache.observed_split_text_w.max(galley.size().x);
                cache.observed_split_half_text_w = text_rect.width();
            }
            let shifted_left = text_left - m.split_scroll_x;
            let child_right = (shifted_left + galley.size().x + 16.0_f32).max(text_right);
            let child_rect = Rect::from_min_max(
                egui::pos2(shifted_left, half_rect.top()),
                egui::pos2(child_right, half_rect.bottom()),
            );
            let mut child = ui.new_child(
                egui::UiBuilder::new()
                    .id_salt((
                        &self.id_salt,
                        "split-half",
                        file_idx,
                        hunk_idx,
                        side,
                        sh.line_idx,
                        sh.slice.start,
                    ))
                    .max_rect(child_rect)
                    .layout(egui::Layout::left_to_right(Align::Center)),
            );
            child.spacing_mut().item_spacing = egui::Vec2::ZERO;
            child.set_clip_rect(text_rect.intersect(half_clip));
            child.add(
                egui::Label::new(galley)
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .selectable(true),
            );
        }
    }
}

struct DiffRenderMetrics {
    row_h: f32,
    card_pad_x: f32,
    old_col_w: f32,
    new_col_w: f32,
    sign_col_w: f32,
    gutter_total_w: f32,
    split_gutter_w: f32,
    effective_split: bool,
    wrap_cols: usize,
    desired_content_w: f32,
    split_half_text_w: f32,
    split_content_text_w: f32,
    max_split_scroll: f32,
    split_scroll_x: f32,
    add_row_bg: Color32,
    add_gutter_bg: Color32,
    add_gutter_ink: Color32,
    add_word_bg: Color32,
    del_row_bg: Color32,
    del_gutter_bg: Color32,
    del_gutter_ink: Color32,
    del_word_bg: Color32,
    ctx_row_bg: Color32,
    ctx_gutter_bg: Color32,
    ctx_gutter_ink: Color32,
    meta_row_bg: Color32,
    meta_text_ink: Color32,
    empty_split_bg: Color32,
    hunk_bg: Color32,
    hunk_hdr_ink: Color32,
    hunk_ctx_ink: Color32,
}

impl DiffRenderMetrics {
    #[allow(clippy::too_many_arguments)]
    fn new(
        parsed: &ParsedDiff,
        max_display_cells: usize,
        max_code_cells: usize,
        observed_max_text_w: f32,
        observed_split_text_w: f32,
        observed_split_half_text_w: f32,
        avail_w: f32,
        char_w: f32,
        row_h: f32,
        effective_split: bool,
        wrap: bool,
        p: theme::Palette,
        dark: bool,
    ) -> Self {
        let old_digits = parsed.max_old_line.max(1).to_string().len().max(2);
        let new_digits = parsed.max_new_line.max(1).to_string().len().max(2);
        let old_col_w = ((old_digits as f32) * char_w + 14.0_f32).max(34.0_f32);
        let new_col_w = ((new_digits as f32) * char_w + 14.0_f32).max(34.0_f32);
        let sign_col_w = 20.0_f32;
        let gutter_total_w = old_col_w + new_col_w + sign_col_w;
        let split_gutter_w = old_col_w.max(new_col_w) + sign_col_w;
        let card_pad_x = 0.0_f32;

        let wrap_cols = if wrap {
            if effective_split {
                let half_text_w =
                    ((avail_w - card_pad_x * 2.0_f32 - 1.0_f32) * 0.5_f32)
                        - split_gutter_w
                        - 14.0_f32;
                (half_text_w / char_w).floor().max(18.0_f32) as usize
            } else {
                let text_w = avail_w - card_pad_x * 2.0_f32 - gutter_total_w - 22.0_f32;
                (text_w / char_w).floor().max(22.0_f32) as usize
            }
        } else {
            0
        };

        let unified_cols = max_display_cells
            .max(parsed.max_line_cols)
            .min(MAX_DISPLAY_LINE_BYTES * 2 + 16) as f32;
        let unified_text_w = (unified_cols * char_w).max(observed_max_text_w);
        let desired_content_w = if wrap || effective_split {
            0.0_f32
        } else {
            (card_pad_x * 2.0_f32 + gutter_total_w + 6.0_f32 + unified_text_w + 24.0_f32).ceil()
        };

        let est_half_text_w =
            (((avail_w - card_pad_x * 2.0_f32 - 1.0_f32) * 0.5_f32) - split_gutter_w - 14.0_f32)
                .max(20.0_f32);
        let split_half_text_w = if observed_split_half_text_w > 20.0_f32
            && observed_split_half_text_w <= est_half_text_w + 16.0_f32
        {
            observed_split_half_text_w
        } else {
            est_half_text_w
        };
        let split_cols = max_code_cells.min(MAX_DISPLAY_LINE_BYTES * 2 + 16) as f32;
        let split_content_text_w =
            ((split_cols * char_w).max(observed_split_text_w) + 20.0_f32).ceil();
        let max_split_scroll = if !wrap && effective_split {
            (split_content_text_w - split_half_text_w).max(0.0_f32)
        } else {
            0.0_f32
        };

        let add_row_bg = p
            .field
            .lerp_to_gamma(theme::GREEN, if dark { 0.12_f32 } else { 0.11_f32 });
        let add_gutter_bg = p
            .field
            .lerp_to_gamma(theme::GREEN, if dark { 0.21_f32 } else { 0.19_f32 });
        let add_gutter_ink = p.ink_on(theme::GREEN, add_gutter_bg);
        let add_word_bg = p
            .field
            .lerp_to_gamma(theme::GREEN, if dark { 0.34_f32 } else { 0.30_f32 });

        let del_row_bg = p
            .field
            .lerp_to_gamma(CORAL, if dark { 0.12_f32 } else { 0.10_f32 });
        let del_gutter_bg = p
            .field
            .lerp_to_gamma(CORAL, if dark { 0.21_f32 } else { 0.18_f32 });
        let del_gutter_ink = p.ink_on(CORAL, del_gutter_bg);
        let del_word_bg = p
            .field
            .lerp_to_gamma(CORAL, if dark { 0.34_f32 } else { 0.28_f32 });

        let ctx_row_bg = p.field;
        let ctx_gutter_bg = if dark {
            p.plinth
        } else {
            p.header.lerp_to_gamma(p.field, 0.48_f32)
        };
        let ctx_gutter_ink = p
            .ink_on(p.muted, ctx_gutter_bg)
            .gamma_multiply(if dark { 0.84_f32 } else { 0.88_f32 });

        let meta_row_bg = p.plinth;
        let meta_text_ink = p.ink_on(p.muted, meta_row_bg);
        let empty_split_bg = if dark {
            p.plinth.lerp_to_gamma(p.canvas, 0.45_f32)
        } else {
            p.header.lerp_to_gamma(p.field, 0.55_f32)
        };

        let hunk_bg = p
            .header
            .lerp_to_gamma(HUNK_BLUE, if dark { 0.14_f32 } else { 0.09_f32 });
        let hunk_hdr_ink = p.ink_on(HUNK_BLUE, hunk_bg);
        let hunk_ctx_ink = p.ink_on(p.muted, hunk_bg);

        Self {
            row_h,
            card_pad_x,
            old_col_w,
            new_col_w,
            sign_col_w,
            gutter_total_w,
            split_gutter_w,
            effective_split,
            wrap_cols,
            desired_content_w,
            split_half_text_w,
            split_content_text_w,
            max_split_scroll,
            split_scroll_x: 0.0_f32,
            add_row_bg,
            add_gutter_bg,
            add_gutter_ink,
            add_word_bg,
            del_row_bg,
            del_gutter_bg,
            del_gutter_ink,
            del_word_bg,
            ctx_row_bg,
            ctx_gutter_bg,
            ctx_gutter_ink,
            meta_row_bg,
            meta_text_ink,
            empty_split_bg,
            hunk_bg,
            hunk_hdr_ink,
            hunk_ctx_ink,
        }
    }
}

impl RenderedView for DiffView {
    fn renderer_id(&self) -> &str {
        "builtin.diff"
    }

    fn label(&self) -> &str {
        "Diff"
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
            ViewCommand::Find(query) => self.set_query(query),
            ViewCommand::Copy => ctx.copy_text(self.source.clone()),
            ViewCommand::ToggleWrap => self.toggle_wrap(),
            ViewCommand::ResetZoom => {}
        }
    }

    fn find_next(&mut self) {
        self.next_match();
    }

    fn find_prev(&mut self) {
        self.prev_match();
    }

    fn find_status(&self) -> Option<(usize, usize)> {
        if self.query.is_empty() {
            None
        } else if self.matches.is_empty() {
            Some((0, 0))
        } else {
            Some((self.active_match.saturating_add(1), self.matches.len()))
        }
    }

    fn find_matches_capped(&self) -> bool {
        self.matches_capped
    }

    fn truncation_notice(&self) -> Option<String> {
        if self.truncated {
            Some(
                "Showing first 16 MiB of diff — file counts, hunks, and Copy patch reflect only the loaded prefix."
                    .to_owned(),
            )
        } else {
            None
        }
    }

    fn set_hosted_chrome(&mut self, hosted: bool) {
        self.show_toolbar = !hosted;
    }

    fn metadata_chips(&self) -> Vec<MetadataChip> {
        let mut chips = vec![
            MetadataChip::plain(format!(
                "{} {}",
                self.parsed.files.len(),
                if self.parsed.files.len() == 1 {
                    "file"
                } else {
                    "files"
                }
            )),
            MetadataChip::tinted(
                format!("+{}", format_usize(self.parsed.total_added)),
                theme::GREEN,
            ),
            MetadataChip::tinted(
                format!("−{}", format_usize(self.parsed.total_removed)),
                CORAL,
            ),
        ];
        if self.truncated {
            chips.push(MetadataChip::tinted(
                "Truncated preview",
                Color32::from_rgb(232, 178, 94),
            ));
        }
        chips
    }

    fn ui(&mut self, ui: &mut Ui, actions: &mut Vec<ShellAction>) {
        self.show(ui, actions);
    }
}

/// Primary unified / git diff renderer (`builtin.diff`, score 92).
pub struct DiffRenderer {
    descriptor: RendererDescriptor,
}

impl DiffRenderer {
    pub fn new() -> Self {
        Self {
            descriptor: RendererDescriptor::builtin(
                "builtin.diff",
                "Diff",
                RendererGroup::Primary,
                92,
                Some(MAX_DIFF_BYTES),
                true,
                "Unified and Git diff viewer with dual line gutters and hunk cards",
            ),
        }
    }
}

impl Default for DiffRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl FileRenderer for DiffRenderer {
    fn descriptor(&self) -> &RendererDescriptor {
        &self.descriptor
    }

    fn score(&self, probe: &FileProbe, _profile: RenderProfile) -> Option<i16> {
        let ext = probe.ext.to_ascii_lowercase();
        let fmt = probe.format_id.to_ascii_lowercase();
        let mime = probe.declared_mime.to_ascii_lowercase();
        if matches!(ext.as_str(), "diff" | "patch" | "rej")
            || matches!(fmt.as_str(), "diff" | "patch" | "unified-diff")
            || matches!(
                mime.as_str(),
                "text/x-diff" | "text/x-patch" | "application/x-patch"
            )
        {
            Some(92)
        } else {
            None
        }
    }

    fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
        let (text, truncated) = input.read_text_capped(MAX_DIFF_BYTES)?;
        let parsed = parse(&text);
        if parsed.files.is_empty() && !is_unified_diff(&text) {
            return Err("File does not contain unified diff hunks.".into());
        }
        let view = DiffView::from_parsed(text, parsed)
            .with_toolbar(false)
            .with_truncated(truncated)
            .with_id_salt(format!("diff:{}", input.display_name));
        Ok(Box::new(view))
    }
}

fn is_wide_glyph(ch: char) -> bool {
    let cp = ch as u32;
    matches!(
        cp,
        0x1100..=0x115F
            | 0x2329..=0x232A
            | 0x2E80..=0x303E
            | 0x3040..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD
    )
}

fn display_cells_wide(line: &str) -> usize {
    let clipped = clip_display_line(line);
    let mut cols = 0_usize;
    for ch in clipped.chars() {
        cols += match ch {
            '\t' => 4,
            c if is_wide_glyph(c) => 2,
            _ => 1,
        };
    }
    if line.len() > clipped.len() {
        cols += 16;
    }
    cols
}

fn compute_max_display_cells(parsed: &ParsedDiff) -> (usize, usize) {
    let mut max_all = parsed.max_line_cols;
    let mut max_code = 0_usize;
    for line in &parsed.preamble {
        max_all = max_all.max(display_cells_wide(line));
    }
    for file in &parsed.files {
        for meta in &file.meta_lines {
            max_all = max_all.max(display_cells_wide(meta));
        }
        for hunk in &file.hunks {
            let hdr_cells = display_cells_wide(&hunk.header)
                + if hunk.section_heading.is_empty() {
                    0
                } else {
                    2 + display_cells_wide(&hunk.section_heading)
                };
            max_all = max_all.max(hdr_cells);
            for line in &hunk.lines {
                let cells = display_cells_wide(&line.text);
                max_all = max_all.max(cells);
                max_code = max_code.max(cells);
            }
        }
    }
    (max_all, max_code)
}

fn paint_split_h_scrollbar(
    ui: &mut Ui,
    id: egui::Id,
    scroll_x: &mut f32,
    m: &DiffRenderMetrics,
    p: theme::Palette,
) {
    let max_scroll = m.max_split_scroll;
    if max_scroll <= 0.5_f32 || m.split_content_text_w <= 1.0_f32 {
        return;
    }
    let bar_w = ui.available_width().max(80.0_f32);
    let bar_h = 14.0_f32;
    let (bar_rect, _) = ui.allocate_exact_size(egui::vec2(bar_w, bar_h), egui::Sense::hover());
    let h_pad = m.card_pad_x.max(6.0_f32);
    let track_rect = Rect::from_min_max(
        egui::pos2(bar_rect.left() + h_pad, bar_rect.top() + 3.0_f32),
        egui::pos2(
            (bar_rect.right() - h_pad).max(bar_rect.left() + h_pad + 32.0_f32),
            bar_rect.bottom() - 2.0_f32,
        ),
    );
    let track_w = track_rect.width().max(32.0_f32);
    let thumb_w =
        ((m.split_half_text_w / m.split_content_text_w) * track_w).clamp(32.0_f32, track_w);
    let travel = (track_w - thumb_w).max(1.0_f32);

    let resp = ui
        .interact(bar_rect, id, egui::Sense::click_and_drag())
        .on_hover_cursor(egui::CursorIcon::PointingHand);

    let frac_before = (*scroll_x / max_scroll).clamp(0.0_f32, 1.0_f32);
    let thumb_rect_before = Rect::from_min_size(
        egui::pos2(track_rect.left() + frac_before * travel, track_rect.top()),
        egui::vec2(thumb_w, track_rect.height()),
    );

    if resp.drag_started() {
        if let Some(pos) = resp.interact_pointer_pos() {
            if !thumb_rect_before.contains(pos) {
                let target = ((pos.x - track_rect.left() - thumb_w * 0.5_f32) / travel)
                    .clamp(0.0_f32, 1.0_f32);
                *scroll_x = target * max_scroll;
            }
        }
    }
    if resp.dragged() {
        let dx = resp.drag_delta().x;
        if dx.abs() > 0.0_f32 {
            *scroll_x = (*scroll_x + (dx / travel) * max_scroll).clamp(0.0_f32, max_scroll);
        }
    } else if resp.clicked() {
        if let Some(pos) = resp.interact_pointer_pos() {
            let target = ((pos.x - track_rect.left() - thumb_w * 0.5_f32) / travel)
                .clamp(0.0_f32, 1.0_f32);
            *scroll_x = target * max_scroll;
        }
    }

    let frac = (*scroll_x / max_scroll).clamp(0.0_f32, 1.0_f32);
    let thumb_rect = Rect::from_min_size(
        egui::pos2(track_rect.left() + frac * travel, track_rect.top()),
        egui::vec2(thumb_w, track_rect.height()),
    );

    let painter = ui.painter();
    painter.rect_filled(bar_rect, CornerRadius::ZERO, p.plinth);
    painter.line_segment(
        [
            egui::pos2(bar_rect.left(), bar_rect.top() + 0.5_f32),
            egui::pos2(bar_rect.right(), bar_rect.top() + 0.5_f32),
        ],
        Stroke::new(0.75_f32, p.hairline),
    );
    let thumb_col = if resp.dragged() {
        p.accent
    } else if resp.hovered() {
        p.muted.gamma_multiply(0.85_f32)
    } else {
        p.muted
            .gamma_multiply(if p.dark { 0.50_f32 } else { 0.74_f32 })
    };
    painter.rect_filled(thumb_rect, CornerRadius::same(4), thumb_col);
}

fn status_color(status: DiffFileStatus, p: theme::Palette) -> Color32 {
    match status {
        DiffFileStatus::Added => theme::GREEN,
        DiffFileStatus::Deleted => CORAL,
        DiffFileStatus::Renamed => p.amber,
        DiffFileStatus::Binary => HUNK_BLUE,
        DiffFileStatus::Modified => p.accent,
    }
}

fn paint_hunk_card_edges(
    painter: &egui::Painter,
    card_rect: Rect,
    is_last_in_hunk: bool,
    border_color: Color32,
) {
    if is_last_in_hunk {
        painter.line_segment(
            [
                egui::pos2(card_rect.left(), card_rect.bottom() - 0.5_f32),
                egui::pos2(card_rect.right(), card_rect.bottom() - 0.5_f32),
            ],
            Stroke::new(1.0_f32, border_color),
        );
    }
}

fn stat_chip(ui: &mut Ui, text: &str, fill: Color32, ink: Color32, border: Color32) {
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(0.75_f32, border))
        .corner_radius(4)
        .inner_margin(egui::Margin::symmetric(6, 1))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(design::mono_bold(text, 11.0_f32).color(ink))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .selectable(false),
            );
        });
}

/// Apply GFM strikethrough (`~~...~~`) to removed Markdown prose, headings, lists,
/// and blockquotes while preserving fenced code blocks and table divider rows.
fn strikethrough_markdown_block(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 32);
    let mut in_fence = false;
    for (idx, line) in raw.lines().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            out.push_str(line);
            continue;
        }
        if in_fence || trimmed.is_empty() || trimmed == ">" {
            out.push_str(line);
            continue;
        }
        // Leave thematic breaks & GFM table alignment separator lines untouched
        if trimmed.chars().all(|c| matches!(c, '-' | '*' | '_' | ' '))
            && trimmed.chars().filter(|c| !c.is_whitespace()).count() >= 3
        {
            out.push_str(line);
            continue;
        }
        if trimmed.starts_with('|')
            && trimmed
                .chars()
                .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
        {
            out.push_str(line);
            continue;
        }
        let indent_len = line.len() - line.trim_start().len();
        let (indent, rest) = line.split_at(indent_len);
        out.push_str(indent);

        // Preserve nested structural prefixes: blockquotes (`> `), headings (`# `),
        // task lists (`- [ ] `), unordered (`- ` / `* ` / `+ `), and ordered (`1. `) lists.
        let mut cursor = rest;
        while let Some(after_quote) = cursor.strip_prefix("> ") {
            out.push_str("> ");
            cursor = after_quote.trim_start_matches(' ');
        }
        let prefix_len = if cursor.starts_with('#') {
            let h = cursor.bytes().take_while(|&b| b == b'#').count();
            if h <= 6 && cursor.as_bytes().get(h) == Some(&b' ') {
                h + 1
            } else {
                0
            }
        } else if cursor.starts_with("- [ ] ")
            || cursor.starts_with("- [x] ")
            || cursor.starts_with("- [X] ")
        {
            6
        } else if cursor.starts_with("- ") || cursor.starts_with("* ") || cursor.starts_with("+ ") {
            2
        } else {
            let digits = cursor.bytes().take_while(u8::is_ascii_digit).count();
            if digits > 0
                && matches!(cursor.as_bytes().get(digits), Some(b'.' | b')'))
                && cursor.as_bytes().get(digits + 1) == Some(&b' ')
            {
                digits + 2
            } else {
                0
            }
        };

        let (prefix, body) = cursor.split_at(prefix_len);
        out.push_str(prefix);
        let body_trim = body.trim();
        if body_trim.is_empty() || body_trim.starts_with("~~") || body_trim.starts_with('|') {
            out.push_str(body);
        } else {
            out.push_str("~~");
            out.push_str(body_trim);
            out.push_str("~~");
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn render_markdown_diff_preview(
    ui: &mut Ui,
    file: &DiffFile,
    compact: bool,
    card_pad_x: f32,
    m: &DiffRenderMetrics,
    small_mono: &FontId,
    p: theme::Palette,
    dark: bool,
) {
    let avail_w = ui.available_width().max(180.0_f32);
    let margin_x = card_pad_x.max(6.0_f32);
    let plate_w = (avail_w - margin_x * 2.0_f32).min(880.0_f32).max(160.0_f32);
    let pad_x = ((avail_w - plate_w) * 0.5_f32).max(margin_x);
    let inner_w = (plate_w - 30.0_f32).max(120.0_f32);
    let default_item_spacing_x = ui.spacing().item_spacing.x;

    ui.horizontal_top(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0_f32;
        ui.add_space(pad_x);
        let card = egui::Frame::new()
            .fill(p.panel)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(egui::Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.vertical(|ui| {
                    ui.set_width(inner_w);
                    ui.spacing_mut().item_spacing.x = default_item_spacing_x;
                    ui.spacing_mut().item_spacing.y = 6.0_f32;

                    if file.hunks.is_empty() {
                        ui.label(
                            design::italic("No text hunks to preview.", theme::SMALL_TEXT)
                                .color(p.muted),
                        );
                        return;
                    }

                    let add_bg = p
                        .panel
                        .lerp_to_gamma(theme::GREEN, if dark { 0.13_f32 } else { 0.08_f32 });
                    let del_bg = p
                        .panel
                        .lerp_to_gamma(CORAL, if dark { 0.12_f32 } else { 0.08_f32 });
                    let add_rail = if dark {
                        theme::GREEN
                    } else {
                        p.ink(theme::GREEN)
                    };
                    let del_rail = if dark {
                        CORAL.gamma_multiply(0.85_f32)
                    } else {
                        p.ink(CORAL)
                    };

                    for (hunk_idx, hunk) in file.hunks.iter().enumerate() {
                        if file.hunks.len() > 1 || !hunk.section_heading.is_empty() {
                            if hunk_idx > 0 {
                                ui.add_space(4.0_f32);
                            }
                            egui::Frame::new()
                                .fill(m.hunk_bg)
                                .corner_radius(CornerRadius::same(4))
                                .inner_margin(egui::Margin::symmetric(8, 3))
                                .show(ui, |ui| {
                                    ui.set_width((inner_w - 16.0_f32).max(60.0_f32));
                                    let text = if hunk.section_heading.is_empty() {
                                        hunk.header.clone()
                                    } else {
                                        format!("{}  {}", hunk.header, hunk.section_heading)
                                    };
                                    ui.label(
                                        RichText::new(text)
                                            .font(small_mono.clone())
                                            .color(m.hunk_hdr_ink),
                                    );
                                });
                        }

                        // Group consecutive lines by DiffLineKind into readable Markdown blocks
                        let mut groups: Vec<(DiffLineKind, Vec<&str>)> = Vec::new();
                        for line in &hunk.lines {
                            if let Some((last_kind, buf)) = groups.last_mut() {
                                if *last_kind == line.kind {
                                    buf.push(line.text.as_str());
                                    continue;
                                }
                            }
                            groups.push((line.kind, vec![line.text.as_str()]));
                        }

                        for (kind, lines) in groups {
                            match kind {
                                DiffLineKind::Meta => {
                                    ui.label(
                                        design::italic(lines.join("\n"), 11.5_f32).color(p.muted),
                                    );
                                }
                                DiffLineKind::Context => {
                                    if compact && lines.len() > 2 {
                                        ui.label(
                                            design::italic(
                                                format!("··· {} unchanged lines ···", lines.len()),
                                                11.5_f32,
                                            )
                                            .color(p.muted),
                                        );
                                    } else {
                                        let md = lines.join("\n");
                                        if !md.trim().is_empty() {
                                            egui::Frame::new()
                                                .fill(Color32::TRANSPARENT)
                                                .inner_margin(egui::Margin {
                                                    left: 10,
                                                    right: 4,
                                                    top: 2,
                                                    bottom: 2,
                                                })
                                                .show(ui, |ui| {
                                                    ui.set_width((inner_w - 14.0_f32).max(80.0_f32));
                                                    crate::desktop::document::markdown(ui, &md);
                                                });
                                        }
                                    }
                                }
                                DiffLineKind::Added => {
                                    let md = lines.join("\n");
                                    if md.trim().is_empty() {
                                        continue;
                                    }
                                    let block = egui::Frame::new()
                                        .fill(add_bg)
                                        .corner_radius(CornerRadius::same(4))
                                        .inner_margin(egui::Margin {
                                            left: 12,
                                            right: 10,
                                            top: 6,
                                            bottom: 6,
                                        })
                                        .show(ui, |ui| {
                                            ui.set_width((inner_w - 22.0_f32).max(80.0_f32));
                                            crate::desktop::document::markdown(ui, &md);
                                        });
                                    let r = block.response.rect;
                                    ui.painter().rect_filled(
                                        Rect::from_min_max(
                                            r.min,
                                            egui::pos2(r.left() + 3.0_f32, r.bottom()),
                                        ),
                                        CornerRadius {
                                            nw: 4,
                                            sw: 4,
                                            ne: 0,
                                            se: 0,
                                        },
                                        add_rail,
                                    );
                                }
                                DiffLineKind::Removed => {
                                    let raw = lines.join("\n");
                                    if raw.trim().is_empty() {
                                        continue;
                                    }
                                    let struck = strikethrough_markdown_block(&raw);
                                    let block = egui::Frame::new()
                                        .fill(del_bg)
                                        .corner_radius(CornerRadius::same(4))
                                        .inner_margin(egui::Margin {
                                            left: 12,
                                            right: 10,
                                            top: 6,
                                            bottom: 6,
                                        })
                                        .show(ui, |ui| {
                                            ui.set_width((inner_w - 22.0_f32).max(80.0_f32));
                                            crate::desktop::document::markdown(ui, &struck);
                                        });
                                    let r = block.response.rect;
                                    ui.painter().rect_filled(
                                        Rect::from_min_max(
                                            r.min,
                                            egui::pos2(r.left() + 3.0_f32, r.bottom()),
                                        ),
                                        CornerRadius {
                                            nw: 4,
                                            sw: 4,
                                            ne: 0,
                                            se: 0,
                                        },
                                        del_rail,
                                    );
                                }
                            }
                        }
                    }
                });
            });
        design::specimen_card_chrome(ui.painter(), card.response.rect, 6.0_f32, None, p, dark);
    });
}
