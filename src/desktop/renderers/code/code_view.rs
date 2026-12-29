//! Virtualized, cached syntax-highlighted source code viewer (`CodeView`,
//! `SyntectCodeView`, and `CodeRenderer`).

use super::find_highlight_colors;
use super::syntax::{
    clamp_char_boundary, highlight_chunk, resolve_backend, HighlightBackend, StyledSpan,
};
use crate::desktop::fmt::{format_bytes, format_count};
use crate::desktop::renderers::search_kit::find_matches_ci;
use crate::desktop::renderers::{
    FileProbe, FileRenderer, MetadataChip, RenderInput, RenderProfile, RenderedView,
    RendererDescriptor, RendererGroup, ShellAction, ViewCapabilities, ViewCommand,
};
use crate::desktop::{design, theme};
use eframe::egui::{self, Align, Color32, FontId, Rect, Stroke, Ui};
use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;

const MAX_CODE_BYTES: u64 = 16 * 1024 * 1024;
const CHUNK_LINES: usize = 64;
const MAX_DISPLAY_LINE_BYTES: usize = 4096;
const MAX_SYNTAX_CACHE_LINES: usize = 4096;
const MAX_JOB_CACHE_ROWS: usize = 1024;
const MAX_SEARCH_MATCHES: usize = 20_000;
const TAB_WIDTH: usize = 4;
const CODE_GUTTER_GAP: f32 = 9.0_f32;
const CODE_RIGHT_MARGIN: f32 = 52.0_f32;

#[derive(Clone, Copy, Debug)]
struct SearchMatch {
    line: usize,
    start: usize,
    end: usize,
}

#[derive(Clone, Debug)]
struct VisualRow {
    line: usize,
    byte_range: Range<usize>,
    is_first: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct GalleyCacheKey {
    dark: bool,
    wrap_cols: usize,
    query_rev: u64,
    active_match: usize,
    galley_epoch: u64,
}

/// Reusable cached, virtualized syntax-highlighted source code viewer.
///
/// Supports all languages bundled with `syntect` via `egui_extras::syntax_highlighting`
/// plus dedicated domain highlighters for HDL (Verilog/SystemVerilog/VHDL), SPICE,
/// Gerber/Excellon CAM, KiCad S-expressions, TOML/INI, and structured logs.
pub struct CodeView {
    text: Arc<str>,
    lines: Vec<Range<usize>>,
    max_line_cols: usize,
    longest_line_candidates: Vec<usize>,
    language: String,
    filename: String,
    display_lang: String,
    backend: HighlightBackend,
    start_line: usize,
    wrap: bool,
    show_toolbar: bool,
    truncated: bool,
    id_salt: String,
    query: String,
    query_rev: u64,
    matches: Vec<SearchMatch>,
    matches_by_line: HashMap<usize, Range<usize>>,
    matches_capped: bool,
    active_match: usize,
    jump_input: String,
    focused_line: Option<usize>,
    pending_scroll_line: Option<usize>,
    syntax_cache_dark: Option<bool>,
    syntax_cache: HashMap<usize, Vec<StyledSpan>>,
    syntax_cache_order: VecDeque<usize>,
    cached_wrap_cols: Option<usize>,
    visual_rows: Vec<VisualRow>,
    galley_cache_key: Option<GalleyCacheKey>,
    galley_cache: HashMap<usize, Arc<egui::Galley>>,
    galley_cache_order: VecDeque<usize>,
    gutter_galley_epoch: Option<u64>,
    gutter_galleys: HashMap<usize, Arc<egui::Galley>>,
    gutter_galley_order: VecDeque<usize>,
    wrap_dot_galley: Option<Arc<egui::Galley>>,
    cached_font_metrics: Option<(u64, f32, f32)>,
    measured_max_text_w: Option<((u64, bool), f32)>,
    observed_max_galley_w: Option<((u64, bool), f32)>,
}

impl CodeView {
    pub fn new(text: impl Into<Arc<str>>, language: impl Into<String>) -> Self {
        let text: Arc<str> = text.into();
        let language: String = language.into();
        let (lines, max_line_cols, longest_line_candidates) = index_lines(&text);
        let first_line = lines.first().map(|r| &text[r.clone()]).unwrap_or("");
        let (backend, display_lang) = resolve_backend(&language, "", first_line);
        let wrap = is_plain_text_prose(&display_lang, "", &language);
        Self {
            text,
            lines,
            max_line_cols,
            longest_line_candidates,
            language,
            filename: String::new(),
            display_lang,
            backend,
            start_line: 1,
            wrap,
            show_toolbar: true,
            truncated: false,
            id_salt: "code-view".to_owned(),
            query: String::new(),
            query_rev: 0,
            matches: Vec::new(),
            matches_by_line: HashMap::new(),
            matches_capped: false,
            active_match: 0,
            jump_input: String::new(),
            focused_line: None,
            pending_scroll_line: None,
            syntax_cache_dark: None,
            syntax_cache: HashMap::new(),
            syntax_cache_order: VecDeque::new(),
            cached_wrap_cols: None,
            visual_rows: Vec::new(),
            galley_cache_key: None,
            galley_cache: HashMap::new(),
            galley_cache_order: VecDeque::new(),
            gutter_galley_epoch: None,
            gutter_galleys: HashMap::new(),
            gutter_galley_order: VecDeque::new(),
            wrap_dot_galley: None,
            cached_font_metrics: None,
            measured_max_text_w: None,
            observed_max_galley_w: None,
        }
    }

    pub fn with_filename(mut self, filename: impl Into<String>) -> Self {
        self.filename = filename.into();
        let first_line = self
            .lines
            .first()
            .map(|r| &self.text[r.clone()])
            .unwrap_or("");
        let (backend, display_lang) = resolve_backend(&self.language, &self.filename, first_line);
        self.backend = backend;
        self.display_lang = display_lang;
        self.wrap = is_plain_text_prose(&self.display_lang, &self.filename, &self.language);
        self.clear_caches();
        self
    }

    pub fn with_toolbar(mut self, show_toolbar: bool) -> Self {
        self.show_toolbar = show_toolbar;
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
            self.focused_line = Some(first.line);
            self.pending_scroll_line = Some(first.line);
        } else {
            self.active_match = 0;
        }
        self.clear_galley_cache();
    }

    pub fn set_wrap(&mut self, wrap: bool) {
        if self.wrap != wrap {
            self.wrap = wrap;
            self.clear_galley_cache();
        }
    }

    pub fn toggle_wrap(&mut self) {
        self.set_wrap(!self.wrap);
    }

    pub fn jump_to_line(&mut self, line_1_based: usize) {
        if self.lines.is_empty() {
            return;
        }
        let target_abs = line_1_based.max(self.start_line);
        let idx = target_abs
            .saturating_sub(self.start_line)
            .min(self.lines.len().saturating_sub(1));
        self.focused_line = Some(idx);
        self.pending_scroll_line = Some(idx);
    }

    pub fn next_match(&mut self) {
        if self.matches.is_empty() {
            return;
        }
        self.active_match = (self.active_match + 1) % self.matches.len();
        let line = self.matches[self.active_match].line;
        self.focused_line = Some(line);
        self.pending_scroll_line = Some(line);
        self.clear_galley_cache();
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
        let line = self.matches[self.active_match].line;
        self.focused_line = Some(line);
        self.pending_scroll_line = Some(line);
        self.clear_galley_cache();
    }

    pub fn line_count(&self) -> usize {
        self.lines.len().max(1)
    }

    pub fn show(&mut self, ui: &mut Ui, actions: &mut Vec<ShellAction>) {
        let dark = ui.visuals().dark_mode;
        let p = theme::palette(ui);

        if self.syntax_cache_dark != Some(dark) {
            self.syntax_cache.clear();
            self.syntax_cache_order.clear();
            self.syntax_cache_dark = Some(dark);
            self.clear_galley_cache();
        }

        let plate = egui::Frame::new()
            .fill(p.field)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(6)
            .inner_margin(0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width().max(1.0_f32));
                ui.spacing_mut().item_spacing.y = 0.0_f32;

                if self.show_toolbar {
                    self.render_toolbar(ui, p, dark, actions);
                    let sep_y = ui.cursor().top();
                    ui.painter().line_segment(
                        [
                            egui::pos2(ui.max_rect().left(), sep_y),
                            egui::pos2(ui.max_rect().right(), sep_y),
                        ],
                        Stroke::new(1.0_f32, p.hairline),
                    );
                }
                if self.truncated
                    && !crate::desktop::renderers::shell::shell_truncation_banner_active(ui.ctx())
                {
                    if let Some(msg) = self.truncation_notice() {
                        crate::desktop::renderers::chrome_kit::amber_notice_banner(ui, &msg);
                    }
                }

                self.render_code_body(ui, p, dark);
            });

        let plate_rect = plate.response.rect;
        design::specimen_card_chrome(ui.painter(), plate_rect, 6.0_f32, None, p, dark);
    }

    fn clear_galley_cache(&mut self) {
        self.galley_cache.clear();
        self.galley_cache_order.clear();
        self.galley_cache_key = None;
        self.gutter_galleys.clear();
        self.gutter_galley_order.clear();
        self.wrap_dot_galley = None;
        self.gutter_galley_epoch = None;
        self.measured_max_text_w = None;
        self.observed_max_galley_w = None;
    }

    fn clear_caches(&mut self) {
        self.syntax_cache.clear();
        self.syntax_cache_order.clear();
        self.syntax_cache_dark = None;
        self.cached_wrap_cols = None;
        self.visual_rows.clear();
        self.clear_galley_cache();
    }

    fn recompute_matches(&mut self) {
        self.matches.clear();
        self.matches_by_line.clear();
        self.matches_capped = false;
        if self.query.is_empty() {
            return;
        }
        let needle = self.query.as_str();
        for (line_idx, range) in self.lines.iter().enumerate() {
            let line = &self.text[range.clone()];
            let found = find_matches_ci(line, needle);
            if found.is_empty() {
                continue;
            }
            let start_idx = self.matches.len();
            for (s, e) in found {
                if self.matches.len() >= MAX_SEARCH_MATCHES {
                    self.matches_capped = true;
                    break;
                }
                self.matches.push(SearchMatch {
                    line: line_idx,
                    start: s,
                    end: e,
                });
            }
            let end_idx = self.matches.len();
            if end_idx > start_idx {
                self.matches_by_line.insert(line_idx, start_idx..end_idx);
            }
            if self.matches_capped {
                break;
            }
        }
    }

    fn render_toolbar(
        &mut self,
        ui: &mut Ui,
        p: theme::Palette,
        dark: bool,
        actions: &mut Vec<ShellAction>,
    ) {
        egui::Frame::new()
            .fill(p.header)
            .inner_margin(egui::Margin::symmetric(10, 5))
            .show(ui, |ui| {
                ui.set_width(ui.available_width().max(1.0_f32));
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                    mini_pill(ui, &self.display_lang, p.accent, p);
                    let line_n = self.line_count();
                    mini_pill(
                        ui,
                        &format!(
                            "{} {} · {}",
                            format_count(line_n as u64),
                            if line_n == 1 { "line" } else { "lines" },
                            format_bytes(self.text.len() as u64)
                        ),
                        p.muted,
                        p,
                    );
                    if self.truncated {
                        mini_pill(ui, "TRUNCATED", p.amber, p);
                    }

                    // Find field
                    let mut query_draft = self.query.clone();
                    let find_resp = ui.add(
                        egui::TextEdit::singleline(&mut query_draft)
                            .hint_text("Find…")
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
                        let chip_text = if count == 0 {
                            "0 matches".to_owned()
                        } else {
                            let suffix = if self.matches_capped { "+" } else { "" };
                            format!("{} / {}{}", self.active_match + 1, count, suffix)
                        };
                        let chip_tone = if count == 0 {
                            Color32::from_rgb(228, 108, 102)
                        } else {
                            p.amber
                        };
                        let chip_fill = chip_tone.gamma_multiply(if dark { 0.18 } else { 0.13 });
                        let chip_ink = p.ink_on(chip_tone, chip_fill);
                        egui::Frame::new()
                            .fill(chip_fill)
                            .stroke(Stroke::new(0.75_f32, chip_tone.gamma_multiply(0.35_f32)))
                            .corner_radius(4)
                            .inner_margin(egui::Margin::symmetric(6, 1))
                            .show(ui, |ui| {
                                ui.label(design::mono_bold(chip_text, 11.0_f32).color(chip_ink));
                            });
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
                        if ui
                            .small_button("×")
                            .on_hover_text("Clear search")
                            .clicked()
                        {
                            self.set_query(String::new());
                        }
                    }

                    // Jump-to-line input
                    let jump_resp = ui
                        .add(
                            egui::TextEdit::singleline(&mut self.jump_input)
                                .hint_text("Ln")
                                .desired_width(50.0_f32),
                        )
                        .on_hover_text("Jump to line number (Enter)");
                    if jump_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        let digits: String = self
                            .jump_input
                            .chars()
                            .filter(|c| c.is_ascii_digit())
                            .collect();
                        if let Ok(line_no) = digits.parse::<usize>() {
                            if line_no > 0 {
                                self.jump_to_line(line_no);
                            }
                        }
                    }

                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .small_button("Copy")
                            .on_hover_text("Copy source text")
                            .clicked()
                        {
                            ui.ctx().copy_text(self.text.to_string());
                            actions.push(ShellAction::Toast("Copied source to clipboard".into()));
                        }
                        let wrap_label = if self.wrap {
                            design::semibold("Wrap", 12.0_f32).color(p.accent)
                        } else {
                            design::medium("Wrap", 12.0_f32).color(p.muted)
                        };
                        if ui
                            .add(egui::Button::new(wrap_label).small().selected(self.wrap))
                            .on_hover_text("Toggle soft line wrapping")
                            .clicked()
                        {
                            self.toggle_wrap();
                        }
                    });
                });
            });
    }

    fn ensure_visual_rows(&mut self, wrap_cols: usize) {
        if self.cached_wrap_cols == Some(wrap_cols) {
            return;
        }
        self.cached_wrap_cols = Some(wrap_cols);
        self.visual_rows.clear();
        self.visual_rows.reserve(self.lines.len());
        for (line_idx, range) in self.lines.iter().enumerate() {
            let line = &self.text[range.clone()];
            if line.is_empty() {
                self.visual_rows.push(VisualRow {
                    line: line_idx,
                    byte_range: 0..0,
                    is_first: true,
                });
                continue;
            }
            let segments = split_wrapped_line(line, wrap_cols);
            for (seg_i, seg_range) in segments.into_iter().enumerate() {
                self.visual_rows.push(VisualRow {
                    line: line_idx,
                    byte_range: seg_range,
                    is_first: seg_i == 0,
                });
            }
        }
    }

    fn ensure_lines_highlighted(
        &mut self,
        ctx: &egui::Context,
        style: &egui::Style,
        p: theme::Palette,
        dark: bool,
        needed_lines: Range<usize>,
    ) {
        if self.lines.is_empty() || needed_lines.is_empty() {
            return;
        }
        let first_chunk = needed_lines.start / CHUNK_LINES;
        let last_chunk = needed_lines.end.saturating_sub(1) / CHUNK_LINES;

        for chunk_idx in first_chunk..=last_chunk {
            let chunk_start = chunk_idx * CHUNK_LINES;
            let chunk_end = (chunk_start + CHUNK_LINES).min(self.lines.len());
            let all_cached = (chunk_start..chunk_end).all(|l| self.syntax_cache.contains_key(&l));
            if all_cached {
                continue;
            }
            let highlighted = highlight_chunk(
                &self.backend,
                &self.text,
                &self.lines,
                chunk_start..chunk_end,
                ctx,
                style,
                p,
                dark,
            );
            for (offset, spans) in highlighted.into_iter().enumerate() {
                let line_idx = chunk_start + offset;
                if !self.syntax_cache.contains_key(&line_idx) {
                    self.syntax_cache_order.push_back(line_idx);
                }
                self.syntax_cache.insert(line_idx, spans);
            }
            evict_syntax_cache(
                &mut self.syntax_cache,
                &mut self.syntax_cache_order,
                &needed_lines,
                MAX_SYNTAX_CACHE_LINES,
            );
        }
    }

    fn build_row_job(
        &self,
        line_idx: usize,
        slice_range: Range<usize>,
        p: theme::Palette,
        dark: bool,
    ) -> egui::text::LayoutJob {
        let full_line = self
            .lines
            .get(line_idx)
            .map(|r| &self.text[r.clone()])
            .unwrap_or("");
        let r0 = slice_range.start.min(full_line.len());
        let r1 = slice_range.end.min(full_line.len()).max(r0);
        let display_cap = if !self.wrap && r1.saturating_sub(r0) > MAX_DISPLAY_LINE_BYTES {
            clamp_char_boundary(full_line, r0 + MAX_DISPLAY_LINE_BYTES)
        } else {
            r1
        };
        let truncated_line = display_cap < r1;

        let font_id = FontId::monospace(theme::MONO_TEXT);
        let bold_font_id = FontId::new(theme::MONO_TEXT, theme::font_mono_bold());
        let plain_fg = p.ink_on(p.text, p.field);
        let mut job = egui::text::LayoutJob {
            halign: Align::LEFT,
            ..Default::default()
        };
        job.wrap.max_width = f32::INFINITY;

        if r0 == display_cap {
            return job;
        }

        let fallback_whole = [StyledSpan {
            range: 0..full_line.len(),
            color: plain_fg,
            italics: false,
            bold: false,
        }];
        let spans = self
            .syntax_cache
            .get(&line_idx)
            .filter(|s| !s.is_empty())
            .map(Vec::as_slice)
            .unwrap_or(&fallback_whole);

        let line_matches = self
            .matches_by_line
            .get(&line_idx)
            .cloned()
            .unwrap_or(0..0);
        let match_ctx = RowMatchContext {
            line_matches: &self.matches[line_matches.clone()],
            first_match_global_idx: line_matches.start,
            active_match: self.active_match,
            p,
            dark,
        };

        let mut col = 0_usize;
        let mut emitted_to = r0;
        let plain_fmt = egui::TextFormat {
            font_id: font_id.clone(),
            color: plain_fg,
            ..Default::default()
        };
        for span in spans {
            let s0 = span.range.start.max(r0);
            let s1 = span.range.end.min(display_cap);
            if s0 >= s1 {
                continue;
            }
            if s0 > emitted_to {
                append_segment_with_matches(
                    &mut job,
                    full_line,
                    emitted_to..s0,
                    &mut col,
                    &plain_fmt,
                    &match_ctx,
                );
            }
            let span_fmt = egui::TextFormat {
                font_id: if span.bold {
                    bold_font_id.clone()
                } else {
                    font_id.clone()
                },
                color: span.color,
                italics: span.italics,
                ..Default::default()
            };
            append_segment_with_matches(
                &mut job,
                full_line,
                s0..s1,
                &mut col,
                &span_fmt,
                &match_ctx,
            );
            emitted_to = s1;
        }

        if emitted_to < display_cap {
            append_segment_with_matches(
                &mut job,
                full_line,
                emitted_to..display_cap,
                &mut col,
                &plain_fmt,
                &match_ctx,
            );
        }

        if truncated_line {
            job.append(
                "  … (long line clipped; enable Wrap or Copy)",
                0.0_f32,
                egui::TextFormat {
                    font_id,
                    color: p.ink_on(p.muted, p.field),
                    italics: true,
                    ..Default::default()
                },
            );
        }

        job
    }

    fn render_code_body(&mut self, ui: &mut Ui, p: theme::Palette, dark: bool) {
        let mono_font = FontId::monospace(theme::MONO_TEXT);
        let galley_epoch = theme::galley_epoch(ui.ctx());
        let max_line = self
            .start_line
            .saturating_add(self.lines.len().saturating_sub(1))
            .max(1);
        let digits = (max_line.checked_ilog10().unwrap_or(0) as usize + 1).max(2);
        let (char_w, max_line_num_w) = match self.cached_font_metrics {
            Some((ep, w, num_w)) if ep == galley_epoch => (w, num_w),
            _ => {
                const SAMPLE: &str = "0000000000000000";
                let reg_w = ui
                    .painter()
                    .layout_no_wrap(SAMPLE.to_owned(), mono_font.clone(), Color32::PLACEHOLDER)
                    .size()
                    .x
                    / (SAMPLE.len() as f32);
                let bold_font = FontId::new(theme::MONO_TEXT, theme::font_mono_bold());
                let bold_w = ui
                    .painter()
                    .layout_no_wrap(SAMPLE.to_owned(), bold_font, Color32::PLACEHOLDER)
                    .size()
                    .x
                    / (SAMPLE.len() as f32);
                let w = reg_w.max(bold_w).max(7.5_f32);
                let max_num_galley = ui.painter().layout_no_wrap(
                    "8".repeat(digits),
                    mono_font.clone(),
                    Color32::PLACEHOLDER,
                );
                let num_w = galley_text_width(&max_num_galley);
                self.cached_font_metrics = Some((galley_epoch, w, num_w));
                (w, num_w)
            }
        };
        let row_h = (ui
            .text_style_height(&egui::TextStyle::Monospace)
            .max(17.0_f32)
            + 3.0_f32)
            .round();
        let viewport_w = ui.available_width().max(1.0_f32);
        let avail_w = viewport_w.max(120.0_f32);
        let gutter_w = (max_line_num_w.max((digits as f32) * char_w) + 18.0_f32)
            .ceil()
            .max(40.0_f32);

        let wrap_cols = if self.wrap {
            let cols = ((avail_w - gutter_w - CODE_GUTTER_GAP - 18.0_f32) / char_w)
                .floor()
                .max(20.0_f32) as usize;
            self.ensure_visual_rows(cols);
            cols
        } else {
            0
        };

        let key = GalleyCacheKey {
            dark,
            wrap_cols,
            query_rev: self.query_rev,
            active_match: self.active_match,
            galley_epoch,
        };
        if self.galley_cache_key != Some(key) {
            self.galley_cache.clear();
            self.galley_cache_order.clear();
            self.galley_cache_key = Some(key);
        }
        if self.gutter_galley_epoch != Some(galley_epoch) {
            self.gutter_galleys.clear();
            self.gutter_galley_order.clear();
            self.wrap_dot_galley = None;
            self.gutter_galley_epoch = Some(galley_epoch);
        }

        let total_rows = if self.wrap {
            self.visual_rows.len().max(1)
        } else {
            self.lines.len().max(1)
        };

        let ctx = ui.ctx().clone();
        let style = ui.style().clone();
        let width_epoch_key = (galley_epoch, dark);

        let measured_text_w = if self.wrap {
            0.0_f32
        } else {
            match self.measured_max_text_w {
                Some((k, w)) if k == width_epoch_key => w,
                _ => {
                    let candidates = self.longest_line_candidates.clone();
                    let mut max_w = 0.0_f32;
                    for line_idx in candidates {
                        if line_idx >= self.lines.len() {
                            continue;
                        }
                        self.ensure_lines_highlighted(
                            &ctx,
                            &style,
                            p,
                            dark,
                            line_idx..(line_idx + 1),
                        );
                        let len = self.lines[line_idx].len();
                        let job = self.build_row_job(line_idx, 0..len, p, dark);
                        let shaped = ui.fonts_mut(|fonts| fonts.layout_job(job));
                        max_w = max_w.max(galley_text_width(&shaped));
                    }
                    self.measured_max_text_w = Some((width_epoch_key, max_w));
                    max_w
                }
            }
        };

        let observed_w = match self.observed_max_galley_w {
            Some((k, w)) if k == width_epoch_key => w,
            _ => {
                self.observed_max_galley_w = Some((width_epoch_key, 0.0_f32));
                0.0_f32
            }
        };
        let content_w = if self.wrap {
            viewport_w
        } else {
            let est_cols = self
                .max_line_cols
                .min(MAX_DISPLAY_LINE_BYTES * TAB_WIDTH + 64) as f32;
            let est_w =
                gutter_w + CODE_GUTTER_GAP + (est_cols * char_w).ceil() + CODE_RIGHT_MARGIN;
            let measured_w = gutter_w + CODE_GUTTER_GAP + measured_text_w + CODE_RIGHT_MARGIN;
            est_w.max(measured_w).max(observed_w).max(viewport_w)
        };
        let has_h_overflow = !self.wrap && content_w > viewport_w + 1.0_f32;

        let scroll_id = egui::Id::new((&self.id_salt, self.wrap, self.text.len()));
        let mut scroll = if self.wrap {
            egui::ScrollArea::vertical()
        } else {
            egui::ScrollArea::both()
        }
        .id_salt(scroll_id)
        .auto_shrink([false, false]);

        if let Some(target_line) = self.pending_scroll_line.take() {
            let target_row = if self.wrap {
                self.visual_rows
                    .iter()
                    .position(|vr| vr.line >= target_line)
                    .unwrap_or(0)
            } else {
                target_line.min(total_rows.saturating_sub(1))
            };
            let offset = (target_row.saturating_sub(3) as f32) * row_h;
            scroll = scroll.vertical_scroll_offset(offset);
        }

        let gutter_bg = if dark {
            p.plinth
        } else {
            p.header.lerp_to_gamma(p.field, 0.48_f32)
        };
        let gutter_fg = p
            .ink_on(p.muted, gutter_bg)
            .gamma_multiply(if dark { 0.84 } else { 0.88 });
        let wrap_dot_fg = gutter_bg.lerp_to_gamma(
            p.ink_on(p.muted, gutter_bg),
            if dark { 0.72_f32 } else { 0.76_f32 },
        );
        let focus_bg = p
            .accent
            .gamma_multiply(if dark { 0.11_f32 } else { 0.08_f32 });

        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0_f32;
            if has_h_overflow {
                let sc = &mut ui.spacing_mut().scroll;
                sc.floating = true;
                sc.bar_width = sc.bar_width.max(8.0_f32);
                sc.floating_width = sc.floating_width.max(6.0_f32);
                sc.floating_allocated_width = sc.floating_allocated_width.max(10.0_f32);
                sc.bar_inner_margin = sc.bar_inner_margin.max(2.0_f32);
                sc.bar_outer_margin = sc.bar_outer_margin.max(2.0_f32);
                sc.dormant_background_opacity = sc.dormant_background_opacity.max(0.55_f32);
                sc.active_background_opacity = sc.active_background_opacity.max(0.72_f32);
                sc.interact_background_opacity = sc.interact_background_opacity.max(0.90_f32);
                sc.dormant_handle_opacity = sc.dormant_handle_opacity.max(0.36_f32);
                sc.active_handle_opacity = sc.active_handle_opacity.max(0.52_f32);
                sc.interact_handle_opacity = sc.interact_handle_opacity.max(0.78_f32);
                ui.visuals_mut().extreme_bg_color = gutter_bg;
            }
            scroll.show_rows(ui, row_h, total_rows, |ui, row_range| {
                let mut expanded_content_w = content_w;
                if !self.wrap {
                    ui.set_min_width(expanded_content_w);
                }
                let needed_lines = if self.wrap {
                    let first = self
                        .visual_rows
                        .get(row_range.start)
                        .map_or(0, |vr| vr.line);
                    let last = self
                        .visual_rows
                        .get(row_range.end.saturating_sub(1))
                        .map_or(first, |vr| vr.line);
                    first..(last + 1).min(self.lines.len())
                } else {
                    row_range.start..row_range.end.min(self.lines.len())
                };
                self.ensure_lines_highlighted(&ctx, &style, p, dark, needed_lines);

                for row_idx in row_range.clone() {
                    let (line_idx, slice_range, is_first) = if self.wrap {
                        if let Some(vr) = self.visual_rows.get(row_idx) {
                            (vr.line, vr.byte_range.clone(), vr.is_first)
                        } else {
                            (0, 0..0, true)
                        }
                    } else {
                        let len = self.lines.get(row_idx).map_or(0, |r| r.len());
                        (row_idx, 0..len, true)
                    };

                    let galley = if let Some(cached) = self.galley_cache.get(&row_idx) {
                        Arc::clone(cached)
                    } else {
                        let built = self.build_row_job(line_idx, slice_range, p, dark);
                        let shaped = ui.fonts_mut(|fonts| fonts.layout_job(built));
                        let mut scanned = 0_usize;
                        let max_scan = self.galley_cache_order.len();
                        while self.galley_cache.len() >= MAX_JOB_CACHE_ROWS && scanned < max_scan {
                            scanned += 1;
                            if let Some(evict) = self.galley_cache_order.pop_front() {
                                if row_range.contains(&evict) {
                                    self.galley_cache_order.push_back(evict);
                                } else {
                                    self.galley_cache.remove(&evict);
                                }
                            } else {
                                break;
                            }
                        }
                        self.galley_cache_order.push_back(row_idx);
                        self.galley_cache.insert(row_idx, Arc::clone(&shaped));
                        shaped
                    };

                    let is_focused = self.focused_line == Some(line_idx);
                    let (num_galley, num_color) = if is_first {
                        let line_no = self.start_line.saturating_add(line_idx);
                        let g = if let Some(cached) = self.gutter_galleys.get(&line_no) {
                            Arc::clone(cached)
                        } else {
                            let shaped = ui.painter().layout_no_wrap(
                                line_no.to_string(),
                                mono_font.clone(),
                                Color32::PLACEHOLDER,
                            );
                            while self.gutter_galleys.len() >= MAX_JOB_CACHE_ROWS {
                                if let Some(evict) = self.gutter_galley_order.pop_front() {
                                    self.gutter_galleys.remove(&evict);
                                } else {
                                    break;
                                }
                            }
                            self.gutter_galley_order.push_back(line_no);
                            self.gutter_galleys.insert(line_no, Arc::clone(&shaped));
                            shaped
                        };
                        (g, if is_focused { p.accent } else { gutter_fg })
                    } else {
                        let g = match &self.wrap_dot_galley {
                            Some(cached) => Arc::clone(cached),
                            None => {
                                let shaped = ui.painter().layout_no_wrap(
                                    "·".to_owned(),
                                    mono_font.clone(),
                                    Color32::PLACEHOLDER,
                                );
                                self.wrap_dot_galley = Some(Arc::clone(&shaped));
                                shaped
                            }
                        };
                        (g, wrap_dot_fg)
                    };
                    let actual_row_w = if self.wrap {
                        content_w
                    } else {
                        let w = gutter_w
                            + CODE_GUTTER_GAP
                            + galley_text_width(&galley)
                            + CODE_RIGHT_MARGIN;
                        if let Some((_, obs)) = &mut self.observed_max_galley_w {
                            if w > *obs {
                                *obs = w;
                            }
                        }
                        if w > expanded_content_w + 0.5_f32 {
                            expanded_content_w = w;
                            ui.set_min_width(expanded_content_w);
                            ctx.request_repaint();
                        }
                        w
                    };
                    let row_w = ui.available_width().max(expanded_content_w).max(actual_row_w);

                    ui.allocate_ui_with_layout(
                        egui::vec2(row_w, row_h),
                        egui::Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 0.0_f32;
                            let row_rect = ui.max_rect();
                            if is_focused {
                                ui.painter().rect_filled(row_rect, 0, focus_bg);
                            }

                            let (gutter_rect, _) = ui.allocate_exact_size(
                                egui::vec2(gutter_w, row_h),
                                egui::Sense::hover(),
                            );
                            ui.painter().rect_filled(
                                gutter_rect,
                                0,
                                if is_focused {
                                    gutter_bg.lerp_to_gamma(p.accent, 0.14_f32)
                                } else {
                                    gutter_bg
                                },
                            );
                            ui.painter().line_segment(
                                [
                                    egui::pos2(gutter_rect.right() - 0.5_f32, gutter_rect.top()),
                                    egui::pos2(gutter_rect.right() - 0.5_f32, gutter_rect.bottom()),
                                ],
                                Stroke::new(1.0_f32, p.hairline),
                            );
                            if is_focused && is_first {
                                ui.painter().rect_filled(
                                    Rect::from_min_max(
                                        gutter_rect.min,
                                        egui::pos2(
                                            gutter_rect.left() + 2.5_f32,
                                            gutter_rect.bottom(),
                                        ),
                                    ),
                                    0,
                                    p.accent,
                                );
                            }

                            let num_pos = egui::Align2::RIGHT_CENTER
                                .anchor_size(
                                    egui::pos2(gutter_rect.right() - 8.0_f32, gutter_rect.center().y),
                                    num_galley.size(),
                                )
                                .min;
                            ui.painter().galley(num_pos, num_galley, num_color);

                            ui.add_space(CODE_GUTTER_GAP);
                            ui.add(
                                egui::Label::new(galley)
                                    .wrap_mode(egui::TextWrapMode::Extend)
                                    .selectable(true),
                            );
                            if !self.wrap {
                                ui.add_space(CODE_RIGHT_MARGIN);
                            }
                        },
                    );
                }
            });
        });
    }
}

impl RenderedView for CodeView {
    fn renderer_id(&self) -> &str {
        "builtin.code"
    }

    fn label(&self) -> &str {
        "Source"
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
            ViewCommand::Copy => ctx.copy_text(self.text.to_string()),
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
                "Showing first 16 MiB of file — search and copy apply to the loaded prefix only."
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
            MetadataChip::tinted(self.display_lang.clone(), theme::ACCENT),
            MetadataChip::plain(format!(
                "{} {}",
                format_count(self.line_count() as u64),
                if self.line_count() == 1 {
                    "line"
                } else {
                    "lines"
                }
            )),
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

/// Registry-backed Syntect code view implementing `RenderedView`.
pub struct SyntectCodeView {
    pub code: CodeView,
    encoding: &'static str,
    line_ending: &'static str,
    total_size: u64,
}

impl SyntectCodeView {
    pub fn from_input(input: &RenderInput) -> Result<Self, String> {
        let (text, truncated) = input.read_text_capped(MAX_CODE_BYTES)?;
        let lang = if !input.probe.ext.is_empty() {
            input.probe.ext.clone()
        } else {
            input.probe.format_id.clone()
        };
        let code = CodeView::new(text, lang)
            .with_filename(&input.display_name)
            .with_toolbar(false)
            .with_truncated(truncated)
            .with_id_salt(format!("syntect-code:{}", input.display_name));
        Ok(Self {
            code,
            encoding: input.probe.encoding,
            line_ending: input.probe.line_ending,
            total_size: input.probe.size,
        })
    }
}

impl RenderedView for SyntectCodeView {
    fn renderer_id(&self) -> &str {
        "builtin.code"
    }

    fn label(&self) -> &str {
        "Source"
    }

    fn capabilities(&self) -> ViewCapabilities {
        self.code.capabilities()
    }

    fn on_command(&mut self, cmd: ViewCommand, ctx: &egui::Context) {
        self.code.on_command(cmd, ctx);
    }

    fn find_next(&mut self) {
        self.code.find_next();
    }

    fn find_prev(&mut self) {
        self.code.find_prev();
    }

    fn find_status(&self) -> Option<(usize, usize)> {
        self.code.find_status()
    }

    fn find_matches_capped(&self) -> bool {
        self.code.find_matches_capped()
    }

    fn truncation_notice(&self) -> Option<String> {
        self.code.truncation_notice()
    }

    fn set_hosted_chrome(&mut self, hosted: bool) {
        self.code.set_hosted_chrome(hosted);
    }

    fn metadata_chips(&self) -> Vec<MetadataChip> {
        let mut chips = self.code.metadata_chips();
        chips.push(MetadataChip::plain(format!(
            "{} · {}",
            self.encoding, self.line_ending
        )));
        if self.total_size > 0 {
            chips.push(MetadataChip::plain(format_bytes(self.total_size)));
        }
        chips
    }

    fn ui(&mut self, ui: &mut Ui, actions: &mut Vec<ShellAction>) {
        self.code.show(ui, actions);
    }
}

/// Universal Syntect + domain-fallback syntax-highlighted Source renderer (`builtin.code`).
pub struct CodeRenderer {
    descriptor: RendererDescriptor,
}

impl CodeRenderer {
    pub fn new() -> Self {
        Self {
            descriptor: RendererDescriptor::builtin(
                "builtin.code",
                "Source",
                RendererGroup::Source,
                80,
                Some(MAX_CODE_BYTES),
                true,
                "Syntax-highlighted source view with virtualized line scrolling and search",
            ),
        }
    }
}

impl Default for CodeRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl FileRenderer for CodeRenderer {
    fn descriptor(&self) -> &RendererDescriptor {
        &self.descriptor
    }

    fn score(&self, probe: &FileProbe, _profile: RenderProfile) -> Option<i16> {
        if !probe.is_text {
            return None;
        }
        let ext = probe.ext.to_ascii_lowercase();
        let fmt = probe.format_id.to_ascii_lowercase();
        if is_specialized_text_format(&ext, &fmt) {
            return Some(45);
        }
        if is_pure_source_file(&ext, &probe.filename) {
            return Some(80);
        }
        Some(45)
    }

    fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
        Ok(Box::new(SyntectCodeView::from_input(input)?))
    }
}

fn is_plain_text_prose(display_lang: &str, filename: &str, language: &str) -> bool {
    let leaf = Path::new(filename)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(filename);
    if leaf.eq_ignore_ascii_case("cmakelists.txt") {
        return false;
    }
    if display_lang.eq_ignore_ascii_case("TEXT") {
        return true;
    }
    let ext = Path::new(filename)
        .extension()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| language.trim());
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "txt" | "text" | "rst" | "adoc"
    )
}

fn is_specialized_text_format(ext: &str, format_id: &str) -> bool {
    matches!(
        format_id,
        "md" | "mdx"
            | "markdown"
            | "mdown"
            | "diff"
            | "patch"
            | "unified-diff"
            | "json"
            | "jsonl"
            | "yaml"
            | "yml"
            | "toml"
            | "csv"
            | "tsv"
            | "svg"
            | "xml"
            | "html"
            | "ipynb"
            | "dot"
            | "graphviz"
            | "mermaid"
            | "plantuml"
            | "kicad_pcb"
            | "kicad_sch"
            | "kicad_mod"
            | "kicad_sym"
            | "kicad_pro"
            | "kicad_wks"
            | "spice"
            | "cir"
            | "sp"
            | "ckt"
            | "gerber"
            | "excellon"
    ) || matches!(
        ext,
        "md" | "mdx"
            | "markdown"
            | "mdown"
            | "mkd"
            | "mkdn"
            | "diff"
            | "patch"
            | "rej"
            | "json"
            | "jsonl"
            | "ndjson"
            | "geojson"
            | "yaml"
            | "yml"
            | "toml"
            | "svg"
            | "xml"
            | "html"
            | "htm"
            | "xhtml"
            | "csv"
            | "tsv"
            | "ipynb"
            | "dot"
            | "gv"
            | "mmd"
            | "mermaid"
            | "puml"
            | "plantuml"
            | "kicad_pcb"
            | "kicad_sch"
            | "kicad_pro"
            | "kicad_mod"
            | "kicad_sym"
            | "kicad_wks"
            | "spice"
            | "cir"
            | "sp"
            | "ckt"
            | "gbr"
            | "ger"
            | "gerber"
            | "gtl"
            | "gbl"
            | "gts"
            | "gbs"
            | "gto"
            | "gbo"
            | "gtp"
            | "gbp"
            | "gko"
            | "gml"
            | "gm1"
            | "gm2"
            | "gm3"
            | "drl"
            | "xln"
            | "exc"
            | "vcd"
    )
}

fn is_pure_source_file(ext: &str, filename: &str) -> bool {
    if matches!(
        ext,
        "rs" | "py"
            | "pyi"
            | "pyw"
            | "c"
            | "h"
            | "cc"
            | "cpp"
            | "cxx"
            | "hh"
            | "hpp"
            | "hxx"
            | "ino"
            | "js"
            | "jsx"
            | "mjs"
            | "cjs"
            | "ts"
            | "tsx"
            | "mts"
            | "cts"
            | "go"
            | "java"
            | "kt"
            | "kts"
            | "scala"
            | "cs"
            | "fs"
            | "swift"
            | "m"
            | "mm"
            | "rb"
            | "php"
            | "pl"
            | "pm"
            | "lua"
            | "r"
            | "jl"
            | "hs"
            | "ml"
            | "mli"
            | "ex"
            | "exs"
            | "erl"
            | "clj"
            | "cljs"
            | "lisp"
            | "scm"
            | "el"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "ps1"
            | "bat"
            | "cmd"
            | "sql"
            | "css"
            | "scss"
            | "sass"
            | "less"
            | "yaml"
            | "yml"
            | "toml"
            | "ini"
            | "cfg"
            | "conf"
            | "env"
            | "zig"
            | "nim"
            | "d"
            | "dart"
            | "groovy"
            | "gradle"
            | "cmake"
            | "mk"
            | "makefile"
            | "dockerfile"
            | "nix"
            | "tf"
            | "hcl"
            | "proto"
            | "graphql"
            | "gql"
            | "glsl"
            | "wgsl"
            | "hlsl"
            | "metal"
            | "cu"
            | "cuh"
            | "asm"
            | "s"
            | "ld"
            | "v"
            | "sv"
            | "vh"
            | "svh"
            | "vhd"
            | "vhdl"
            | "cir"
            | "sp"
            | "spice"
            | "net"
            | "tex"
            | "latex"
            | "sty"
            | "cls"
            | "bib"
            | "awk"
            | "sed"
            | "vim"
            | "log"
            | "logs"
    ) {
        return true;
    }
    let leaf = Path::new(filename)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(filename);
    matches!(
        leaf.to_ascii_lowercase().as_str(),
        "makefile"
            | "gnumakefile"
            | "dockerfile"
            | "cmakelists.txt"
            | "justfile"
            | "vagrantfile"
            | "rakefile"
            | "gemfile"
            | "cargo.lock"
            | ".bashrc"
            | ".zshrc"
            | ".profile"
            | ".gitignore"
            | ".env"
    )
}

fn push_top_candidate(top: &mut Vec<(usize, usize)>, line_idx: usize, score: usize, cap: usize) {
    if score == 0 {
        return;
    }
    if top.len() < cap {
        top.push((score, line_idx));
        return;
    }
    if let Some((min_pos, &(min_score, _))) =
        top.iter().enumerate().min_by_key(|&(_, &(s, _))| s)
    {
        if score > min_score {
            top[min_pos] = (score, line_idx);
        }
    }
}

fn index_lines(text: &str) -> (Vec<Range<usize>>, usize, Vec<usize>) {
    let mut lines = Vec::new();
    let mut max_cols = 0_usize;
    let mut top_by_cols: Vec<(usize, usize)> = Vec::with_capacity(4);
    let mut top_by_wide: Vec<(usize, usize)> = Vec::with_capacity(2);
    let mut top_by_bytes: Vec<(usize, usize)> = Vec::with_capacity(2);

    let mut record = |line_idx: usize, line: &str| {
        let (cols, wide_cols, byte_score) = line_width_scores(line);
        max_cols = max_cols.max(cols);
        push_top_candidate(&mut top_by_cols, line_idx, cols, 4);
        push_top_candidate(&mut top_by_wide, line_idx, wide_cols, 2);
        push_top_candidate(&mut top_by_bytes, line_idx, byte_score, 2);
    };

    let bytes = text.as_bytes();
    let mut start = 0_usize;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'\n' {
            let end = if i > start && bytes[i - 1] == b'\r' {
                i - 1
            } else {
                i
            };
            let idx = lines.len();
            record(idx, &text[start..end]);
            lines.push(start..end);
            start = i + 1;
        }
    }
    if start < text.len() || lines.is_empty() {
        let end = if text.len() > start && bytes[text.len() - 1] == b'\r' {
            text.len() - 1
        } else {
            text.len()
        };
        let idx = lines.len();
        record(idx, &text[start..end]);
        lines.push(start..end);
    }

    let mut candidates = Vec::with_capacity(8);
    for (_, idx) in top_by_cols
        .into_iter()
        .chain(top_by_wide)
        .chain(top_by_bytes)
    {
        if !candidates.contains(&idx) {
            candidates.push(idx);
        }
    }
    (lines, max_cols, candidates)
}

fn is_wide_char(ch: char) -> bool {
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

fn char_display_cols(ch: char) -> usize {
    if ch == '\t' {
        TAB_WIDTH
    } else if ch.is_ascii() {
        1
    } else if is_wide_char(ch) {
        2
    } else {
        1
    }
}

fn char_advance_cols(ch: char, col: usize) -> usize {
    if ch == '\t' {
        TAB_WIDTH - (col % TAB_WIDTH)
    } else {
        char_display_cols(ch)
    }
}

fn line_width_scores(line: &str) -> (usize, usize, usize) {
    let clipped_end = if line.len() > MAX_DISPLAY_LINE_BYTES {
        clamp_char_boundary(line, MAX_DISPLAY_LINE_BYTES)
    } else {
        line.len()
    };
    let mut cols = 0_usize;
    let mut wide_cols = 0_usize;
    for ch in line[..clipped_end].chars() {
        let step = char_advance_cols(ch, cols);
        cols += step;
        wide_cols += if ch == '\t' {
            step
        } else if ch.is_ascii() {
            1
        } else if is_wide_char(ch) {
            3
        } else {
            2
        };
    }
    let mut byte_score = clipped_end;
    if clipped_end < line.len() {
        // Reserve width for the clipped-line notice appended in `build_row_job`.
        cols += 46;
        wide_cols += 48;
        byte_score += 48;
    }
    (cols, wide_cols, byte_score)
}

fn galley_text_width(galley: &egui::Galley) -> f32 {
    let mut w = galley.size().x.max(0.0_f32);
    if galley.rect.max.x.is_finite() {
        w = w.max(galley.rect.max.x);
    }
    if galley.mesh_bounds.max.x.is_finite() {
        w = w.max(galley.mesh_bounds.max.x);
    }
    w.ceil()
}

fn split_wrapped_line(line: &str, max_cols: usize) -> Vec<Range<usize>> {
    let limit = max_cols.max(16);
    let mut out = Vec::new();
    let mut seg_start = 0_usize;
    let mut cols = 0_usize;
    let mut last_space_after: Option<usize> = None;
    let mut last_space_cols = 0_usize;

    for (byte_idx, ch) in line.char_indices() {
        let w = char_advance_cols(ch, cols);
        if cols + w > limit && byte_idx > seg_start {
            let split_at = match last_space_after {
                Some(sp) if sp > seg_start && cols.saturating_sub(last_space_cols) <= 14 => sp,
                _ => byte_idx,
            };
            out.push(seg_start..split_at);
            seg_start = split_at;
            cols = 0;
            for c in line[seg_start..byte_idx].chars() {
                cols += char_advance_cols(c, cols);
            }
            last_space_after = None;
            last_space_cols = 0;
        }
        cols += char_advance_cols(ch, cols);
        if ch.is_ascii_whitespace() {
            last_space_after = Some(byte_idx + ch.len_utf8());
            last_space_cols = cols;
        }
    }
    if seg_start < line.len() || out.is_empty() {
        out.push(seg_start..line.len());
    }
    out
}

struct RowMatchContext<'a> {
    line_matches: &'a [SearchMatch],
    first_match_global_idx: usize,
    active_match: usize,
    p: theme::Palette,
    dark: bool,
}

fn append_tab_expanded(
    job: &mut egui::text::LayoutJob,
    text: &str,
    col: &mut usize,
    format: egui::TextFormat,
) {
    if !text.contains('\t') {
        for ch in text.chars() {
            *col += char_display_cols(ch);
        }
        job.append(text, 0.0_f32, format);
        return;
    }
    let mut buf = String::with_capacity(text.len() + 8);
    for ch in text.chars() {
        if ch == '\t' {
            let spaces = TAB_WIDTH - (*col % TAB_WIDTH);
            for _ in 0..spaces {
                buf.push(' ');
            }
            *col += spaces;
        } else {
            buf.push(ch);
            *col += char_display_cols(ch);
        }
    }
    job.append(&buf, 0.0_f32, format);
}

fn append_segment_with_matches(
    job: &mut egui::text::LayoutJob,
    line: &str,
    seg: Range<usize>,
    col: &mut usize,
    base_fmt: &egui::TextFormat,
    ctx: &RowMatchContext<'_>,
) {
    if seg.start >= seg.end {
        return;
    }
    if ctx.line_matches.is_empty() {
        append_tab_expanded(job, &line[seg], col, base_fmt.clone());
        return;
    }

    let mut cur = seg.start;
    for (local_i, m) in ctx.line_matches.iter().enumerate() {
        if m.end <= cur {
            continue;
        }
        if m.start >= seg.end {
            break;
        }
        let ov_start = m.start.max(cur);
        let ov_end = m.end.min(seg.end);
        if ov_start > cur {
            append_tab_expanded(job, &line[cur..ov_start], col, base_fmt.clone());
        }
        let global_idx = ctx.first_match_global_idx + local_i;
        let is_active = global_idx == ctx.active_match;
        let (bg, fg) = find_highlight_colors(ctx.p, ctx.dark, is_active);
        let mut match_fmt = base_fmt.clone();
        match_fmt.color = fg;
        match_fmt.background = bg;
        match_fmt.expand_bg = if is_active { 1.5_f32 } else { 1.25_f32 };
        append_tab_expanded(job, &line[ov_start..ov_end], col, match_fmt);
        cur = ov_end;
    }
    if cur < seg.end {
        append_tab_expanded(job, &line[cur..seg.end], col, base_fmt.clone());
    }
}

fn evict_syntax_cache<V>(
    cache: &mut std::collections::HashMap<usize, V>,
    order: &mut std::collections::VecDeque<usize>,
    needed_lines: &Range<usize>,
    cap: usize,
) {
    let mut scanned = 0_usize;
    let max_scan = order.len();
    while cache.len() > cap && scanned < max_scan {
        scanned += 1;
        let Some(evict) = order.pop_front() else {
            break;
        };
        if needed_lines.contains(&evict) {
            order.push_back(evict);
        } else {
            cache.remove(&evict);
        }
    }
}

fn mini_pill(ui: &mut Ui, text: &str, color: Color32, p: theme::Palette) {
    let fg = p.ink_on(color, p.plinth);
    egui::Frame::new()
        .fill(p.plinth)
        .stroke(Stroke::new(0.75_f32, p.hairline))
        .corner_radius(4)
        .inner_margin(egui::Margin::symmetric(6, 1))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(design::mono_bold(text, 10.5_f32).color(fg))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .selectable(false),
            );
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, VecDeque};

    #[test]
    fn evict_syntax_cache_requeues_needed_lines_and_respects_cap() {
        let mut cache: HashMap<usize, u8> = HashMap::new();
        let mut order: VecDeque<usize> = VecDeque::new();
        let cap = 4;

        // Scroll across 10 windows of 4 lines each; needed lines are pinned during
        // their window but must remain in `order` so they evict after scrolling past.
        for window_start in (0..40).step_by(2) {
            let needed = window_start..(window_start + 4);
            for line in needed.clone() {
                if !cache.contains_key(&line) {
                    order.push_back(line);
                }
                cache.insert(line, 1);
            }
            evict_syntax_cache(&mut cache, &mut order, &needed, cap);
            assert!(
                cache.len() <= cap,
                "cache leaked past cap: len={} cap={cap}",
                cache.len()
            );
            for line in needed {
                assert!(cache.contains_key(&line));
            }
        }
        assert_eq!(cache.len(), cap);
        assert_eq!(order.len(), cap);
    }
}
