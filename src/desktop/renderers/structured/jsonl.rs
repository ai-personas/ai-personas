//! Tabular union-of-keys view and structured record inspector for JSONL / NDJSON.

use super::common::{
    chip_pill, compact_action_button, compact_seg_button, compact_tinted_seg_button,
    copy_with_toast, counted, format_count, hairline_bar_26, hairline_bar_28, json_scalar_cell,
    render_jsonl_record_body, single_line_excerpt, MAX_STRUCTURED_BYTES,
};
use crate::desktop::renderers::{
    chrome_kit, shell, FileProbe, FileRenderer, MetadataChip, RenderInput, RenderProfile,
    RenderedView, RendererDescriptor, RendererGroup, ShellAction, ViewCapabilities, ViewCommand,
};
use crate::desktop::{data_view, design, theme};
use eframe::egui::{self, RichText, Stroke, Ui};
use std::collections::BTreeSet;

pub struct JsonlRenderer {
    descriptor: RendererDescriptor,
}

impl JsonlRenderer {
    pub fn new() -> Self {
        Self {
            descriptor: RendererDescriptor::builtin(
                "builtin.jsonl",
                "Records",
                RendererGroup::Structured,
                90,
                Some(24 * 1024 * 1024),
                true,
                "Tabular union-of-keys view and structured record inspector for JSONL / NDJSON",
            ),
        }
    }
}

impl Default for JsonlRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl FileRenderer for JsonlRenderer {
    fn descriptor(&self) -> &RendererDescriptor {
        &self.descriptor
    }

    fn score(&self, probe: &FileProbe, _profile: RenderProfile) -> Option<i16> {
        if !probe.is_text {
            return None;
        }
        let ext = probe.ext.as_str();
        let fmt = probe.format_id.as_str();
        if matches!(ext, "jsonl" | "ndjson")
            || matches!(fmt, "jsonl" | "ndjson")
            || matches!(
                probe.declared_mime.as_str(),
                "application/jsonl" | "application/x-ndjson" | "application/ndjson"
            )
        {
            return Some(90);
        }
        None
    }

    fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
        let (text, truncated) = input.read_text_capped(MAX_STRUCTURED_BYTES)?;
        let mut records: Vec<(usize, serde_json::Value)> = Vec::new();
        let mut parse_errors: Vec<(usize, String, String)> = Vec::new();
        let mut total_parse_errors: usize = 0;
        let mut key_order: Vec<String> = Vec::new();
        let mut seen_keys: BTreeSet<String> = BTreeSet::new();
        let mut has_non_object = false;

        for (idx, raw_line) in text.lines().enumerate() {
            let trimmed = raw_line.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<serde_json::Value>(trimmed) {
                Ok(val) => {
                    if let Some(map) = val.as_object() {
                        for k in map.keys() {
                            if seen_keys.insert(k.clone()) {
                                key_order.push(k.clone());
                            }
                        }
                    } else {
                        has_non_object = true;
                    }
                    records.push((idx + 1, val));
                }
                Err(err) => {
                    total_parse_errors = total_parse_errors.saturating_add(1);
                    if parse_errors.len() < 100 {
                        parse_errors.push((
                            idx + 1,
                            err.to_string(),
                            single_line_excerpt(trimmed, 80),
                        ));
                    }
                }
            }
        }

        if records.is_empty() {
            return Err("No valid JSON records found in JSONL stream.".into());
        }
        if has_non_object && seen_keys.insert("_value".to_owned()) {
            key_order.push("_value".to_owned());
        }
        if key_order.is_empty() {
            key_order.push("_value".to_owned());
        }

        let mut rows: Vec<Vec<String>> = Vec::with_capacity(records.len() + 1);
        rows.push(key_order.clone());
        for (_, val) in &records {
            let mut row = Vec::with_capacity(key_order.len());
            match val {
                serde_json::Value::Object(map) => {
                    for k in &key_order {
                        let cell = map.get(k).map(json_scalar_cell).unwrap_or_default();
                        row.push(cell);
                    }
                }
                other => {
                    for k in &key_order {
                        if k == "_value" {
                            row.push(json_scalar_cell(other));
                        } else {
                            row.push(String::new());
                        }
                    }
                }
            }
            rows.push(row);
        }

        let mut cached_chips = vec![
            MetadataChip::plain(counted(records.len(), "record", "records")),
            MetadataChip::plain(counted(key_order.len(), "key", "keys")),
        ];
        if total_parse_errors > 0 {
            let err_chip = if total_parse_errors > parse_errors.len() {
                format!(
                    "{total_parse_errors} malformed lines (showing first {})",
                    parse_errors.len()
                )
            } else {
                counted(total_parse_errors, "malformed line", "malformed lines")
            };
            cached_chips.push(MetadataChip::tinted(err_chip, chrome_kit::AMBER_TONE));
        }
        if truncated {
            cached_chips.push(MetadataChip::tinted(
                "Truncated at 24 MiB",
                chrome_kit::AMBER_TONE,
            ));
        }

        Ok(Box::new(JsonlView {
            rows,
            records,
            parse_errors,
            total_parse_errors,
            truncated,
            cached_chips,
            mode: JsonlMode::Table,
            inspector_index: 0,
            inspector_filter: String::new(),
            inspector_needle_lower: String::new(),
            inspector_filtered_indices: Vec::new(),
            inspector_filter_dirty: false,
            record_haystacks: None,
            show_errors: false,
            hosted_chrome: false,
            table: data_view::TableView::with_header(Some(true)),
        }))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JsonlMode {
    Table,
    Inspect,
}

struct JsonlView {
    rows: Vec<Vec<String>>,
    records: Vec<(usize, serde_json::Value)>,
    parse_errors: Vec<(usize, String, String)>,
    total_parse_errors: usize,
    truncated: bool,
    cached_chips: Vec<MetadataChip>,
    mode: JsonlMode,
    inspector_index: usize,
    inspector_filter: String,
    inspector_needle_lower: String,
    inspector_filtered_indices: Vec<usize>,
    inspector_filter_dirty: bool,
    record_haystacks: Option<Vec<String>>,
    show_errors: bool,
    hosted_chrome: bool,
    table: data_view::TableView,
}

impl JsonlView {
    fn ensure_inspector_filter(&mut self) {
        if !self.inspector_filter_dirty {
            return;
        }
        self.inspector_filtered_indices.clear();
        if !self.inspector_needle_lower.is_empty() {
            let haystacks = self.record_haystacks.get_or_insert_with(|| {
                self.records
                    .iter()
                    .map(|(_, val)| val.to_string().to_lowercase())
                    .collect()
            });
            for (i, hay) in haystacks.iter().enumerate() {
                if hay.contains(&self.inspector_needle_lower) {
                    self.inspector_filtered_indices.push(i);
                }
            }
        }
        self.inspector_filter_dirty = false;
    }

    fn filtered_record_count(&self) -> usize {
        if self.inspector_needle_lower.is_empty() {
            self.records.len()
        } else {
            self.inspector_filtered_indices.len()
        }
    }

    fn filtered_record_at(&self, pos: usize) -> Option<usize> {
        if self.inspector_needle_lower.is_empty() {
            (pos < self.records.len()).then_some(pos)
        } else {
            self.inspector_filtered_indices.get(pos).copied()
        }
    }
}

impl RenderedView for JsonlView {
    fn renderer_id(&self) -> &str {
        "builtin.jsonl"
    }

    fn label(&self) -> &str {
        "Records"
    }

    fn capabilities(&self) -> ViewCapabilities {
        ViewCapabilities {
            searchable: true,
            copyable: true,
            zoomable: false,
            wrappable: false,
        }
    }

    fn on_command(&mut self, cmd: ViewCommand, ctx: &egui::Context) {
        match cmd {
            ViewCommand::Find(q) => {
                self.table.set_filter(q.clone());
                if self.inspector_filter != q {
                    self.inspector_filter = q;
                    self.inspector_needle_lower = self.inspector_filter.trim().to_lowercase();
                    self.inspector_index = 0;
                    self.inspector_filter_dirty = true;
                    if self.mode == JsonlMode::Inspect {
                        self.ensure_inspector_filter();
                    }
                }
            }
            ViewCommand::Copy => {
                self.ensure_inspector_filter();
                let total = self.filtered_record_count();
                let rec_idx = self.filtered_record_at(self.inspector_index.min(total.saturating_sub(1)));
                if let Some((_, val)) = rec_idx.and_then(|i| self.records.get(i)) {
                    if let Ok(pretty) = serde_json::to_string_pretty(val) {
                        ctx.copy_text(pretty);
                    }
                }
            }
            ViewCommand::ResetZoom | ViewCommand::ToggleWrap => {}
        }
    }

    fn find_next(&mut self) {
        match self.mode {
            JsonlMode::Table => self.table.find_next(&self.rows),
            JsonlMode::Inspect => {
                if !self.inspector_needle_lower.is_empty() {
                    self.ensure_inspector_filter();
                    let total = self.filtered_record_count();
                    if total > 0 {
                        self.inspector_index = (self.inspector_index + 1) % total;
                    }
                }
            }
        }
    }

    fn find_prev(&mut self) {
        match self.mode {
            JsonlMode::Table => self.table.find_prev(&self.rows),
            JsonlMode::Inspect => {
                if !self.inspector_needle_lower.is_empty() {
                    self.ensure_inspector_filter();
                    let total = self.filtered_record_count();
                    if total > 0 {
                        self.inspector_index = if self.inspector_index == 0 {
                            total.saturating_sub(1)
                        } else {
                            self.inspector_index.saturating_sub(1)
                        };
                    }
                }
            }
        }
    }

    fn find_status(&self) -> Option<(usize, usize)> {
        match self.mode {
            JsonlMode::Table => self.table.filter_match_count(&self.rows),
            JsonlMode::Inspect => {
                if self.inspector_needle_lower.is_empty() {
                    return None;
                }
                let total = self.filtered_record_count();
                if total == 0 {
                    Some((0, 0))
                } else {
                    let cur = self.inspector_index.min(total.saturating_sub(1)) + 1;
                    Some((cur, total))
                }
            }
        }
    }

    fn set_hosted_chrome(&mut self, hosted: bool) {
        self.hosted_chrome = hosted;
        self.table.set_hosted_chrome(hosted);
    }

    fn metadata_chips(&self) -> Vec<MetadataChip> {
        self.cached_chips.clone()
    }

    fn truncation_notice(&self) -> Option<String> {
        if self.truncated {
            Some(
                "Showing first 24 MiB of JSONL stream — record counts, schema union, and parse errors reflect only the loaded prefix."
                    .to_owned(),
            )
        } else {
            None
        }
    }

    fn ui(&mut self, ui: &mut Ui, actions: &mut Vec<ShellAction>) {
        let p = theme::palette(ui);
        let safe = shell::hud_safe_zones(ui.ctx());

        if self.truncated && !shell::shell_truncation_banner_active(ui.ctx()) {
            if let Some(msg) = self.truncation_notice() {
                chrome_kit::amber_notice_banner(ui, &msg);
            }
        }

        if self.mode == JsonlMode::Inspect {
            self.ensure_inspector_filter();
        }
        let inspect_total = if self.mode == JsonlMode::Inspect {
            self.filtered_record_count()
        } else {
            0
        };
        let merged_inspect_nav =
            self.hosted_chrome && self.mode == JsonlMode::Inspect && inspect_total > 0;
        let merged_line_no = if merged_inspect_nav {
            self.inspector_index = self.inspector_index.min(inspect_total.saturating_sub(1));
            let rec_idx = self.filtered_record_at(self.inspector_index).unwrap_or(0);
            self.records[rec_idx].0
        } else {
            0
        };
        let inline_parse_warnings = self.total_parse_errors > 0 && safe.top_right_inset > 0.0_f32;
        let show_errors = self.show_errors;
        let parse_err_count = self.total_parse_errors;
        let shown_err_count = self.parse_errors.len();
        let parse_err_summary = if parse_err_count > shown_err_count {
            format!("{parse_err_count} malformed lines (showing first {shown_err_count})")
        } else {
            counted(parse_err_count, "malformed line", "malformed lines")
        };
        let mut next_mode = self.mode;
        let mut next_idx = self.inspector_index;
        let mut toggled_err_left = false;
        let mut toggled_err_right = false;

        // ONE sleek hairline mode switcher row (merging ◀ Record N / M ▶ L# when hosted in Inspect
        // mode so we never stack two full bars, and keeping warnings clear of top-right Find).
        let render_top_left = |ui: &mut Ui| {
            if compact_seg_button(
                ui,
                "Table & Plot",
                next_mode == JsonlMode::Table,
                p,
            )
            .clicked()
            {
                next_mode = JsonlMode::Table;
            }
            if compact_seg_button(
                ui,
                "Record Inspector",
                next_mode == JsonlMode::Inspect,
                p,
            )
            .clicked()
            {
                next_mode = JsonlMode::Inspect;
            }
            if merged_inspect_nav {
                design::divider_v(ui, 14.0_f32);
                let prev_resp = ui.add_enabled(
                    next_idx > 0,
                    egui::Button::new(RichText::new("◀").size(11.5_f32).color(p.muted))
                        .small()
                        .corner_radius(4)
                        .frame_when_inactive(false),
                );
                if prev_resp.on_hover_text("Previous record").clicked() {
                    next_idx = next_idx.saturating_sub(1);
                }
                ui.label(
                    RichText::new("Record")
                        .size(11.5_f32)
                        .color(p.muted),
                );
                let mut pos = next_idx + 1;
                ui.add(egui::DragValue::new(&mut pos).range(1..=inspect_total));
                next_idx = pos
                    .saturating_sub(1)
                    .min(inspect_total.saturating_sub(1));
                ui.label(
                    RichText::new(format!("/ {}", format_count(inspect_total)))
                        .monospace()
                        .size(11.5_f32)
                        .color(p.muted),
                );
                let next_resp = ui.add_enabled(
                    next_idx + 1 < inspect_total,
                    egui::Button::new(RichText::new("▶").size(11.5_f32).color(p.muted))
                        .small()
                        .corner_radius(4)
                        .frame_when_inactive(false),
                );
                if next_resp.on_hover_text("Next record").clicked() {
                    next_idx += 1;
                }
                design::divider_v(ui, 14.0_f32);
                ui.label(
                    RichText::new(format!("L{}", format_count(merged_line_no)))
                        .monospace()
                        .size(11.0_f32)
                        .color(p.muted),
                );
            }
            if inline_parse_warnings {
                design::divider_v(ui, 14.0_f32);
                let err_lbl = format!(
                    "{parse_err_summary} {}",
                    if show_errors { "▾" } else { "▸" }
                );
                if compact_tinted_seg_button(
                    ui,
                    &err_lbl,
                    show_errors,
                    p.amber,
                    p,
                )
                .clicked()
                {
                    toggled_err_left = true;
                }
            }
        };
        let render_top_right = |ui: &mut Ui| {
            if parse_err_count > 0 && !inline_parse_warnings {
                let err_lbl = format!(
                    "{parse_err_summary} {}",
                    if show_errors { "▾" } else { "▸" }
                );
                if compact_tinted_seg_button(
                    ui,
                    &err_lbl,
                    show_errors,
                    p.amber,
                    p,
                )
                .clicked()
                {
                    toggled_err_right = true;
                }
            }
        };
        if merged_inspect_nav {
            hairline_bar_28(ui, render_top_left, render_top_right);
        } else {
            hairline_bar_26(ui, render_top_left, render_top_right);
        }
        let switched_mode = next_mode != self.mode;
        self.mode = next_mode;
        self.inspector_index = next_idx;
        if toggled_err_left || toggled_err_right {
            self.show_errors = !self.show_errors;
        }
        if switched_mode && self.hosted_chrome {
            ui.ctx().request_repaint();
        }
        if self.show_errors && !self.parse_errors.is_empty() {
            ui.add_space(4.0_f32);
            egui::Frame::new()
                .fill(p.panel)
                .stroke(Stroke::new(1.0_f32, p.amber.gamma_multiply(0.45_f32)))
                .corner_radius(6)
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width().max(1.0_f32));
                    if self.total_parse_errors > self.parse_errors.len() {
                        ui.label(
                            RichText::new(format!(
                                "{} malformed lines (showing first {})",
                                self.total_parse_errors,
                                self.parse_errors.len()
                            ))
                            .size(11.0_f32)
                            .color(p.ink(p.amber)),
                        );
                        ui.add_space(3.0_f32);
                    }
                    egui::ScrollArea::vertical()
                        .id_salt("jsonl-parse-errors")
                        .max_height(110.0_f32)
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            for (line, err, excerpt) in &self.parse_errors {
                                ui.horizontal_wrapped(|ui| {
                                    chip_pill(
                                        ui,
                                        &format!("L{line}"),
                                        p.plinth,
                                        p.hairline,
                                        p.ink(theme::ACCENT),
                                    );
                                    ui.label(
                                        RichText::new(err)
                                            .size(11.5_f32)
                                            .color(p.text),
                                    );
                                    ui.label(
                                        RichText::new(excerpt)
                                            .monospace()
                                            .size(11.0_f32)
                                            .color(p.muted),
                                    );
                                });
                            }
                        });
                });
        }

        match self.mode {
            JsonlMode::Table => {
                self.table.ui(ui, &self.rows);
            }
            JsonlMode::Inspect => {
                self.ensure_inspector_filter();
                let total = self.filtered_record_count();

                if total == 0 {
                    ui.add_space(12.0_f32);
                    ui.label(
                        RichText::new("No JSONL records match the current filter.")
                            .size(theme::SMALL_TEXT)
                            .color(p.muted),
                    );
                    return;
                }

                self.inspector_index = self.inspector_index.min(total.saturating_sub(1));
                let rec_idx = self.filtered_record_at(self.inspector_index).unwrap_or(0);
                let (line_no, val) = &self.records[rec_idx];
                let line_no = *line_no;
                let filtering_inspector = !self.inspector_needle_lower.is_empty();
                let total_records = self.records.len();
                let mut copy_req: Option<(String, String)> = None;

                if !self.hosted_chrome {
                    // Standalone record navigation strip with matched pill + Copy JSON button
                    hairline_bar_28(
                        ui,
                        |ui| {
                            let prev_resp = ui.add_enabled(
                                self.inspector_index > 0,
                                egui::Button::new(RichText::new("◀").size(11.5_f32).color(p.muted))
                                    .small()
                                    .corner_radius(4)
                                    .frame_when_inactive(false),
                            );
                            if prev_resp.on_hover_text("Previous record").clicked() {
                                self.inspector_index = self.inspector_index.saturating_sub(1);
                            }
                            ui.label(
                                RichText::new("Record")
                                    .size(11.5_f32)
                                    .color(p.muted),
                            );
                            let mut pos = self.inspector_index + 1;
                            ui.add(egui::DragValue::new(&mut pos).range(1..=total));
                            self.inspector_index =
                                pos.saturating_sub(1).min(total.saturating_sub(1));
                            ui.label(
                                RichText::new(format!("/ {}", format_count(total)))
                                    .monospace()
                                    .size(11.5_f32)
                                    .color(p.muted),
                            );
                            let next_resp = ui.add_enabled(
                                self.inspector_index + 1 < total,
                                egui::Button::new(RichText::new("▶").size(11.5_f32).color(p.muted))
                                    .small()
                                    .corner_radius(4)
                                    .frame_when_inactive(false),
                            );
                            if next_resp.on_hover_text("Next record").clicked() {
                                self.inspector_index += 1;
                            }
                            design::divider_v(ui, 14.0_f32);
                            ui.label(
                                RichText::new(format!("L{}", format_count(line_no)))
                                    .monospace()
                                    .size(11.0_f32)
                                    .color(p.muted),
                            );
                            if filtering_inspector {
                                chip_pill(
                                    ui,
                                    &format!(
                                        "{} / {}",
                                        format_count(total),
                                        format_count(total_records)
                                    ),
                                    p.plinth,
                                    p.hairline,
                                    p.ink(p.accent),
                                );
                            }
                        },
                        |ui| {
                            let copy_btn = compact_action_button(ui, "Copy JSON", p)
                                .on_hover_text("Copy pretty JSON (Shift+click for compact line)");
                            if copy_btn.clicked() {
                                let shift = ui.input(|i| i.modifiers.shift);
                                if shift {
                                    copy_req = Some((
                                        val.to_string(),
                                        format!("Copied JSON line {line_no}"),
                                    ));
                                } else {
                                    let pretty = serde_json::to_string_pretty(val)
                                        .unwrap_or_else(|_| val.to_string());
                                    copy_req = Some((
                                        pretty,
                                        format!("Copied record #{}", rec_idx + 1),
                                    ));
                                }
                            }
                        },
                    );
                }

                if let Some((txt, toast)) = copy_req {
                    copy_with_toast(ui.ctx(), actions, txt, toast);
                }

                let active_idx = self
                    .filtered_record_at(self.inspector_index.min(total.saturating_sub(1)))
                    .unwrap_or(rec_idx);
                let (_, active_val) = &self.records[active_idx];
                let needle = self.inspector_needle_lower.as_str();
                egui::ScrollArea::vertical()
                    .id_salt(("jsonl-inspector-body", active_idx))
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        egui::Frame::new()
                            .fill(p.panel)
                            .inner_margin(egui::Margin::symmetric(10, 8))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width().max(1.0_f32));
                                ui.push_id(("jsonl-record-body", active_idx), |ui| {
                                    render_jsonl_record_body(ui, active_val, needle);
                                });
                            });
                    });
            }
        }
    }
}
