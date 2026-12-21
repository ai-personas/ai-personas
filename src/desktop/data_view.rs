//! Structure and numeric plots without assumptions about a task's domain or units.
mod row_order;
use super::{design, theme};
use eframe::egui::{self, Align, Color32, CornerRadius, FontId, RichText, Stroke, Ui};
use row_order::RowOrder;
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatasetTruncation {
    pub cols_truncated: bool,
    pub rows_truncated: bool,
    pub shown_rows: usize,
    pub total_rows: usize,
    pub shown_cols: usize,
    pub total_cols: Option<usize>,
}

impl DatasetTruncation {
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.cols_truncated {
            if let Some(total) = self.total_cols {
                parts.push(format!(
                    "showing {} of {} columns ({MAX_JSON_COLS}-column cap)",
                    DisplayCount(self.shown_cols),
                    DisplayCount(total),
                ));
            } else {
                parts.push(format!("columns capped at {MAX_JSON_COLS}"));
            }
        }
        if self.rows_truncated {
            parts.push(format!(
                "showing {} of {} rows (2,000,000-cell cap)",
                DisplayCount(self.shown_rows),
                DisplayCount(self.total_rows),
            ));
        }
        format!("JSON table projection truncated — {}.", parts.join(" · "))
    }

    pub fn chip_label(&self) -> String {
        match (self.cols_truncated, self.rows_truncated) {
            (true, true) => format!(
                "Capped ({} cols · {}/{} rows)",
                self.shown_cols, self.shown_rows, self.total_rows
            ),
            (true, false) => format!("Cols capped at {}", self.shown_cols),
            (false, true) => format!("Rows capped ({}/{})", self.shown_rows, self.total_rows),
            (false, false) => String::new(),
        }
    }
}

pub struct Dataset {
    /// Exact JSON Pointer; an empty pointer denotes the document root.
    pub pointer: String,
    pub rows: Vec<Vec<String>>,
    pub header: Option<bool>,
    pub truncation: Option<DatasetTruncation>,
}

/// Shared by the full file viewer and immutable package previews.
pub(super) fn delimited_rows(text: &str, tsv: bool) -> Result<Vec<Vec<String>>, csv::Error> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    // Some instruments write fixed-width numeric columns under a .tsv filename.
    if tsv && !text.contains(['\t', '"']) {
        let rows: Vec<Vec<String>> = text.lines().filter(|line| !line.trim().is_empty())
            .map(|line| line.split_ascii_whitespace().map(str::to_owned).collect()).collect();
        if rows.len() > 1 && rows[0].len() > 1 && rows[1..].iter().all(|r|
            r.len() == rows[0].len() && r.iter().all(|v| v.parse::<f64>().is_ok())) {
            return Ok(rows);
        }
    }
    csv::ReaderBuilder::new().has_headers(false).flexible(true)
        .delimiter(if tsv { b'\t' } else { b',' }).from_reader(text.as_bytes())
        .records().map(|r| r.map(|r| r.iter().map(str::to_owned).collect())).collect()
}

/// Discover tabular representations by structure, without guessing which data
/// constitute simulation results or assigning meaning or units to columns.
pub fn json_datasets(value: &serde_json::Value) -> Vec<Dataset> {
    let mut datasets = Vec::new();
    let mut pending = vec![(String::new(), value)];
    while let Some((pointer, value)) = pending.pop() {
        if let Some((rows, truncation)) = json_rows_detailed(value) {
            let header = if value.as_array().is_some_and(|items| {
                !items.is_empty() && items.iter().all(serde_json::Value::is_array)
            }) {
                None
            } else {
                Some(true)
            };
            datasets.push(Dataset {
                pointer: pointer.clone(),
                rows,
                header,
                truncation,
            });
            // A column-array object already represents one table. Its scalar
            // columns are not additional datasets. Likewise, scalar matrix rows
            // are rows of the selected table, not hundreds of new choices.
            if value.is_object() || value.as_array().is_some_and(|items| {
                items.iter().all(|row| row.as_array().is_some_and(|cells| {
                    cells.iter().all(|cell| !cell.is_array() && !cell.is_object())
                }))
            }) {
                continue;
            }
        }
        match value {
            serde_json::Value::Object(map) => {
                for (key, child) in map.iter().rev() {
                    let escaped: Cow<'_, str> = if key.contains(['~', '/']) {
                        Cow::Owned(key.replace('~', "~0").replace('/', "~1"))
                    } else {
                        Cow::Borrowed(key.as_str())
                    };
                    pending.push((format!("{pointer}/{escaped}"), child));
                }
            }
            serde_json::Value::Array(items) => {
                for (index, child) in items.iter().enumerate().rev() {
                    if child.is_object() || child.is_array() {
                        pending.push((format!("{pointer}/{index}"), child));
                    }
                }
            }
            _ => {}
        }
    }
    datasets
}

const MAX_JSON_COLS: usize = 256;
const MAX_JSON_CELLS: usize = 2_000_000;

fn build_dataset_truncation(
    cols_truncated: bool,
    rows_truncated: bool,
    shown_rows: usize,
    total_rows: usize,
    shown_cols: usize,
    total_cols: Option<usize>,
) -> Option<DatasetTruncation> {
    if cols_truncated || rows_truncated {
        Some(DatasetTruncation {
            cols_truncated,
            rows_truncated,
            shown_rows,
            total_rows,
            shown_cols,
            total_cols,
        })
    } else {
        None
    }
}

/// Project JSON records or column arrays without guessing a domain schema,
/// returning structured truncation metadata alongside pure table rows.
fn json_rows_detailed(
    value: &serde_json::Value,
) -> Option<(Vec<Vec<String>>, Option<DatasetTruncation>)> {
    let cell = |v: &serde_json::Value| {
        v.as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| v.to_string())
    };
    if let Some(items) = value.as_array() {
        if items.is_empty() {
            return None;
        }
        if items.iter().all(serde_json::Value::is_object) {
            let mut keys_set: BTreeSet<&str> = BTreeSet::new();
            let mut cols_truncated = false;
            for v in items {
                for key in v.as_object().unwrap().keys() {
                    let k = key.as_str();
                    if keys_set.contains(k) {
                        continue;
                    }
                    if keys_set.len() < MAX_JSON_COLS {
                        keys_set.insert(k);
                    } else {
                        cols_truncated = true;
                    }
                }
            }
            let keys: Vec<String> = keys_set.into_iter().map(str::to_owned).collect();
            let shown_cols = keys.len();
            let col_count = shown_cols.max(1);
            let max_rows = (MAX_JSON_CELLS / col_count).max(1);
            let take_rows = items.len().min(max_rows);
            let rows_truncated = items.len() > take_rows;
            let mut rows = Vec::with_capacity(take_rows + 1);
            rows.push(keys.clone());
            rows.extend(items.iter().take(take_rows).map(|v| {
                let obj = v.as_object().unwrap();
                keys.iter()
                    .map(|k| obj.get(k).map(cell).unwrap_or_default())
                    .collect()
            }));
            let truncation = build_dataset_truncation(
                cols_truncated,
                rows_truncated,
                take_rows,
                items.len(),
                shown_cols,
                None,
            );
            return Some((rows, truncation));
        }
        if items.iter().all(serde_json::Value::is_array) {
            let mut rows = Vec::new();
            let mut emitted_cells = 0_usize;
            let mut cols_truncated = false;
            let mut rows_truncated = false;
            let mut max_shown_cols = 0_usize;
            let mut max_raw_cols = 0_usize;
            for item in items {
                let arr = item.as_array().unwrap();
                let take_cols = arr.len().min(MAX_JSON_COLS);
                let row_cells = take_cols.max(1);
                if emitted_cells.saturating_add(row_cells) > MAX_JSON_CELLS && !rows.is_empty() {
                    rows_truncated = true;
                    break;
                }
                max_raw_cols = max_raw_cols.max(arr.len());
                if arr.len() > MAX_JSON_COLS {
                    cols_truncated = true;
                }
                max_shown_cols = max_shown_cols.max(take_cols);
                emitted_cells = emitted_cells.saturating_add(row_cells);
                rows.push(arr.iter().take(take_cols).map(cell).collect());
            }
            let shown_rows = rows.len();
            let truncation = build_dataset_truncation(
                cols_truncated,
                rows_truncated,
                shown_rows,
                items.len(),
                max_shown_cols,
                cols_truncated.then_some(max_raw_cols),
            );
            return Some((rows, truncation));
        }
        if items.iter().all(|v| !v.is_object() && !v.is_array()) {
            let take_rows = items.len().min(MAX_JSON_CELLS);
            let rows_truncated = items.len() > take_rows;
            let mut rows = Vec::with_capacity(take_rows + 1);
            rows.push(vec!["Value".to_owned()]);
            rows.extend(items.iter().take(take_rows).map(|v| vec![cell(v)]));
            let truncation = build_dataset_truncation(
                false,
                rows_truncated,
                take_rows,
                items.len(),
                1,
                None,
            );
            return Some((rows, truncation));
        }
    }
    if let Some(map) = value.as_object() {
        if map.is_empty()
            || !map.values().all(|column| {
                column
                    .as_array()
                    .is_some_and(|items| items.iter().all(|v| !v.is_object() && !v.is_array()))
            })
        {
            return None;
        }
        let cols_truncated = map.len() > MAX_JSON_COLS;
        let header: Vec<String> = map.keys().take(MAX_JSON_COLS).cloned().collect();
        let cols: Vec<&[serde_json::Value]> = map
            .values()
            .take(MAX_JSON_COLS)
            .map(|v| v.as_array().unwrap().as_slice())
            .collect();
        let total_rows = cols.iter().map(|c| c.len()).max().unwrap_or(0);
        let shown_cols = cols.len();
        let col_count = shown_cols.max(1);
        let max_rows = (MAX_JSON_CELLS / col_count).max(1);
        let take_rows = total_rows.min(max_rows);
        let rows_truncated = total_rows > take_rows;
        let mut rows = Vec::with_capacity(take_rows + 1);
        rows.push(header);
        for i in 0..take_rows {
            rows.push(
                cols.iter()
                    .map(|col| col.get(i).map(cell).unwrap_or_default())
                    .collect(),
            );
        }
        let truncation = build_dataset_truncation(
            cols_truncated,
            rows_truncated,
            take_rows,
            total_rows,
            shown_cols,
            cols_truncated.then_some(map.len()),
        );
        return Some((rows, truncation));
    }
    None
}

#[derive(Clone, Debug, Default)]
pub(crate) enum RichCell {
    #[default]
    Plain,
    SqlNull,
    SqlBlob {
        total_bytes: usize,
        preview: Vec<u8>,
    },
}

struct StackStr<const N: usize> {
    buf: [u8; N],
    len: usize,
    overflowed: bool,
}

impl<const N: usize> StackStr<N> {
    fn new() -> Self {
        Self {
            buf: [0; N],
            len: 0,
            overflowed: false,
        }
    }

    fn clear(&mut self) {
        self.len = 0;
        self.overflowed = false;
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl<const N: usize> std::fmt::Write for StackStr<N> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        let bytes = s.as_bytes();
        if self.len + bytes.len() > N {
            self.overflowed = true;
            return Err(std::fmt::Error);
        }
        self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
        self.len += bytes.len();
        Ok(())
    }
}

struct DisplayByteSize(usize);

impl std::fmt::Display for DisplayByteSize {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let bytes = self.0;
        if bytes < 1024 {
            write!(f, "{bytes} B")
        } else if bytes < 1024 * 1024 {
            write!(f, "{:.1} KB", bytes as f64 / 1024.0_f64)
        } else if bytes < 1024 * 1024 * 1024 {
            write!(f, "{:.1} MB", bytes as f64 / (1024.0_f64 * 1024.0_f64))
        } else {
            write!(
                f,
                "{:.2} GB",
                bytes as f64 / (1024.0_f64 * 1024.0_f64 * 1024.0_f64)
            )
        }
    }
}

pub(crate) fn format_byte_size(bytes: usize) -> String {
    DisplayByteSize(bytes).to_string()
}

fn format_count_buf(mut n: usize, buf: &mut [u8; 26]) -> &str {
    let mut pos = buf.len();
    let mut group = 0_u8;
    loop {
        if group == 3 {
            pos -= 1;
            buf[pos] = b',';
            group = 0;
        }
        pos -= 1;
        buf[pos] = b'0' + (n % 10) as u8;
        n /= 10;
        group += 1;
        if n == 0 {
            break;
        }
    }
    std::str::from_utf8(&buf[pos..]).unwrap_or("")
}

fn formatted_count_len(n: usize) -> usize {
    let digits = if n == 0 {
        1
    } else {
        (n.ilog10() as usize) + 1
    };
    digits + (digits - 1) / 3
}

struct DisplayCount(usize);

impl std::fmt::Display for DisplayCount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut buf = [0_u8; 26];
        f.write_str(format_count_buf(self.0, &mut buf))
    }
}

struct DisplayCounted<'a>(usize, &'a str, &'a str);

impl std::fmt::Display for DisplayCounted<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {}",
            DisplayCount(self.0),
            if self.0 == 1 { self.1 } else { self.2 }
        )
    }
}

fn find_ascii_ignore_case(haystack: &[u8], needle_lower: &[u8]) -> Option<usize> {
    let nlen = needle_lower.len();
    if nlen == 0 {
        return Some(0);
    }
    if nlen > haystack.len() {
        return None;
    }
    let first = needle_lower[0];
    let last_start = haystack.len() - nlen;
    let mut i = 0_usize;
    while i <= last_start {
        if haystack[i].to_ascii_lowercase() == first {
            let mut matched = true;
            let mut j = 1_usize;
            while j < nlen {
                if haystack[i + j].to_ascii_lowercase() != needle_lower[j] {
                    matched = false;
                    break;
                }
                j += 1;
            }
            if matched {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn contains_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle_lower.is_ascii() {
        find_ascii_ignore_case(haystack.as_bytes(), needle_lower.as_bytes()).is_some()
    } else {
        haystack.to_lowercase().contains(needle_lower)
    }
}

fn on_hover_text_lazy(resp: egui::Response, build: impl FnOnce() -> String) -> egui::Response {
    resp.on_hover_ui(|ui| {
        ui.set_max_width(ui.spacing().tooltip_width);
        ui.add(egui::Label::new(build()));
    })
}

fn column_label<'a>(rows: &'a [Vec<String>], has_header: bool, c: usize) -> Cow<'a, str> {
    if has_header {
        if let Some(name) = rows.first().and_then(|r| r.get(c)).filter(|n| !n.is_empty()) {
            return Cow::Borrowed(name.as_str());
        }
    }
    Cow::Owned(format!("Column {}", c + 1))
}

fn truncate_inline_cow<'a>(text: &'a str, max_chars: usize) -> Cow<'a, str> {
    if text.chars().nth(max_chars).is_none() {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(super::document::truncate_words(text, max_chars))
    }
}

fn highlighted_layout_job(
    text: &str,
    needle: &str,
    font_id: FontId,
    color: Color32,
    hl_bg: Color32,
    p: theme::Palette,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    let base = egui::TextFormat {
        font_id,
        color,
        ..Default::default()
    };
    if needle.is_empty() {
        job.append(text, 0.0_f32, base);
        return job;
    }
    let hl_fmt = egui::TextFormat {
        color: p.ink_on(color, hl_bg),
        background: hl_bg,
        ..base.clone()
    };
    if text.is_ascii() && needle.is_ascii() {
        let hbytes = text.as_bytes();
        let nbytes = needle.as_bytes();
        let mut cursor = 0_usize;
        while let Some(pos) = find_ascii_ignore_case(&hbytes[cursor..], nbytes) {
            let start = cursor + pos;
            let end = start + nbytes.len();
            if start > cursor {
                job.append(&text[cursor..start], 0.0_f32, base.clone());
            }
            job.append(&text[start..end], 0.0_f32, hl_fmt.clone());
            cursor = end;
        }
        if cursor < text.len() {
            job.append(&text[cursor..], 0.0_f32, base);
        }
        return job;
    }
    let lower = text.to_lowercase();
    if lower.len() != text.len() {
        // Non-ASCII case-folding length mismatch: fall back to tinting the whole token if matched.
        if lower.contains(needle) {
            job.append(text, 0.0_f32, hl_fmt);
        } else {
            job.append(text, 0.0_f32, base);
        }
        return job;
    }
    let mut cursor = 0_usize;
    while let Some(pos) = lower[cursor..].find(needle) {
        let start = cursor + pos;
        let end = start + needle.len();
        if start > cursor {
            if let Some(before) = text.get(cursor..start) {
                job.append(before, 0.0_f32, base.clone());
            }
        }
        if let Some(hit) = text.get(start..end) {
            job.append(hit, 0.0_f32, hl_fmt.clone());
        }
        cursor = end;
    }
    if cursor < text.len() {
        if let Some(tail) = text.get(cursor..) {
            job.append(tail, 0.0_f32, base);
        }
    }
    job
}

#[derive(Clone, Default)]
struct ParamsTreeState {
    filter: String,
}

#[derive(Clone, Copy)]
struct JsonNodeMatch {
    matched: bool,
    end: usize,
}

fn number_matches_ignore_case(n: &serde_json::Number, needle: &str) -> bool {
    let mut buf = StackStr::<64>::new();
    if write!(buf, "{n}").is_ok() && !buf.overflowed {
        contains_ignore_case(buf.as_str(), needle)
    } else {
        contains_ignore_case(&n.to_string(), needle)
    }
}

fn collect_json_matches(
    key: &str,
    value: &serde_json::Value,
    needle: &str,
    out: &mut Vec<JsonNodeMatch>,
) -> (bool, usize) {
    let idx = out.len();
    out.push(JsonNodeMatch {
        matched: false,
        end: 0,
    });
    let self_hit = contains_ignore_case(key, needle);
    let (matched, hits) = match value {
        serde_json::Value::Object(map) => {
            let mut any_child = false;
            let mut child_hits = 0_usize;
            for (k, v) in map {
                let (cm, ch) = collect_json_matches(k, v, needle, out);
                any_child |= cm;
                child_hits += ch;
            }
            (self_hit || any_child, usize::from(self_hit) + child_hits)
        }
        serde_json::Value::Array(items) => {
            let mut any_child = false;
            let mut child_hits = 0_usize;
            let mut idx_buf = StackStr::<24>::new();
            for (i, v) in items.iter().enumerate() {
                idx_buf.clear();
                let _ = write!(idx_buf, "[{i}]");
                let (cm, ch) = collect_json_matches(idx_buf.as_str(), v, needle, out);
                any_child |= cm;
                child_hits += ch;
            }
            (self_hit || any_child, usize::from(self_hit) + child_hits)
        }
        serde_json::Value::Null => {
            let m = self_hit || "null".contains(needle);
            (m, usize::from(m))
        }
        serde_json::Value::Bool(b) => {
            let m = self_hit || (if *b { "true" } else { "false" }).contains(needle);
            (m, usize::from(m))
        }
        serde_json::Value::Number(n) => {
            let m = self_hit || number_matches_ignore_case(n, needle);
            (m, usize::from(m))
        }
        serde_json::Value::String(s) => {
            let m = self_hit || contains_ignore_case(s, needle);
            (m, usize::from(m))
        }
    };
    out[idx] = JsonNodeMatch {
        matched,
        end: out.len(),
    };
    (matched, hits)
}

pub fn parameters(ui: &mut Ui, value: &serde_json::Value) {
    let p = theme::palette(ui);
    let state_id = ui.id().with("json-params-state");
    let mut state = ui
        .data(|d| d.get_temp::<ParamsTreeState>(state_id))
        .unwrap_or_default();
    let has_children = match value {
        serde_json::Value::Object(map) => !map.is_empty(),
        serde_json::Value::Array(items) => !items.is_empty(),
        _ => false,
    };
    let mut force_open: Option<bool> = None;
    let mut state_dirty = false;
    let mut needle = state.filter.trim().to_lowercase();
    let mut filtering = !needle.is_empty();
    let mut match_nodes = Vec::new();
    let mut total_hits = if filtering {
        collect_json_matches("Parameters", value, &needle, &mut match_nodes).1
    } else {
        0
    };

    if has_children {
        let mut filter_changed = false;
        let avail_w = ui.available_width().max(1.0_f32);
        let strip_resp = ui.scope(|ui| {
            ui.set_width(avail_w);
            ui.spacing_mut().interact_size.y = 20.0_f32;
            ui.spacing_mut().button_padding = egui::vec2(6.0_f32, 2.0_f32);
            ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 2.0_f32);

            let draw_left = |ui: &mut Ui,
                             filter: &mut String,
                             filter_changed: &mut bool,
                             filtering: bool,
                             total_hits: usize| {
                let (icon_rect, _) =
                    ui.allocate_exact_size(egui::vec2(13.0_f32, 13.0_f32), egui::Sense::hover());
                theme::paint_icon(ui.painter(), icon_rect, theme::Icon::Search, p.muted);
                let search_w = (ui.available_width() - if filtering { 92.0_f32 } else { 8.0_f32 })
                    .clamp(96.0_f32, 190.0_f32)
                    .min(ui.available_width().max(48.0_f32));
                if ui
                    .add(
                        egui::TextEdit::singleline(filter)
                            .hint_text("Filter keys or values…")
                            .font(FontId::proportional(12.0_f32))
                            .desired_width(search_w),
                    )
                    .changed()
                {
                    *filter_changed = true;
                }
                if !filter.is_empty()
                    && ui
                        .add(
                            egui::Button::new(RichText::new("×").size(12.0_f32).color(p.muted))
                                .small()
                                .frame(false),
                        )
                        .on_hover_text("Clear filter")
                        .clicked()
                {
                    filter.clear();
                    *filter_changed = true;
                }
                if filtering {
                    let hits_text = format!("{}", DisplayCounted(total_hits, "match", "matches"));
                    let hits_rt = if total_hits > 0 {
                        design::mono_bold(hits_text, 11.5_f32).color(p.accent)
                    } else {
                        RichText::new(hits_text)
                            .monospace()
                            .size(11.5_f32)
                            .color(p.muted)
                    };
                    ui.label(hits_rt);
                }
            };

            if avail_w >= 340.0_f32 {
                egui::Sides::new()
                    .height(22.0_f32)
                    .spacing(6.0_f32)
                    .shrink_left()
                    .show(
                        ui,
                        |ui| {
                            draw_left(ui, &mut state.filter, &mut filter_changed, filtering, total_hits);
                        },
                        |ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        design::medium("Collapse", 11.5_f32).color(p.muted),
                                    )
                                    .small()
                                    .frame_when_inactive(false),
                                )
                                .on_hover_text("Collapse all nested objects and arrays")
                                .clicked()
                            {
                                force_open = Some(false);
                            }
                            if ui
                                .add(
                                    egui::Button::new(
                                        design::medium("Expand", 11.5_f32).color(p.muted),
                                    )
                                    .small()
                                    .frame_when_inactive(false),
                                )
                                .on_hover_text("Expand all nested objects and arrays")
                                .clicked()
                            {
                                force_open = Some(true);
                            }
                        },
                    );
            } else {
                ui.horizontal_wrapped(|ui| {
                    draw_left(ui, &mut state.filter, &mut filter_changed, filtering, total_hits);
                    if ui
                        .add(
                            egui::Button::new(design::medium("Expand", 11.5_f32).color(p.muted))
                                .small()
                                .frame_when_inactive(false),
                        )
                        .on_hover_text("Expand all nested objects and arrays")
                        .clicked()
                    {
                        force_open = Some(true);
                    }
                    if ui
                        .add(
                            egui::Button::new(design::medium("Collapse", 11.5_f32).color(p.muted))
                                .small()
                                .frame_when_inactive(false),
                        )
                        .on_hover_text("Collapse all nested objects and arrays")
                        .clicked()
                    {
                        force_open = Some(false);
                    }
                });
            }
        });
        let r = strip_resp.response.rect;
        ui.painter().hline(
            r.x_range(),
            r.bottom() + 2.0_f32,
            Stroke::new(1.0_f32, p.hairline),
        );
        ui.add_space(3.0_f32);

        if filter_changed {
            state_dirty = true;
            needle = state.filter.trim().to_lowercase();
            filtering = !needle.is_empty();
            match_nodes.clear();
            total_hits = if filtering {
                collect_json_matches("Parameters", value, &needle, &mut match_nodes).1
            } else {
                0
            };
        }
    }

    let key_col_base = (ui.available_width() * 0.28_f32).clamp(104.0_f32, 184.0_f32);
    let colon_color = p.hairline.lerp_to_gamma(p.muted, 0.45_f32);

    #[allow(clippy::too_many_arguments)]
    fn entry(
        ui: &mut Ui,
        key: &str,
        value: &serde_json::Value,
        depth: usize,
        needle: &str,
        force_open: Option<bool>,
        key_col_base: f32,
        p: theme::Palette,
        colon_color: Color32,
        match_nodes: Option<&[JsonNodeMatch]>,
        cursor: &mut usize,
    ) {
        let skip_end = if let Some(nodes) = match_nodes {
            let node = nodes[*cursor];
            *cursor += 1;
            if !node.matched {
                *cursor = node.end;
                return;
            }
            Some(node.end)
        } else {
            None
        };
        let filtering = !needle.is_empty();
        let open_cmd = force_open.or_else(|| filtering.then_some(true));
        let key_w = (key_col_base - (depth as f32) * 10.0_f32)
            .clamp(76.0_f32, key_col_base)
            .min((ui.available_width() * 0.42_f32).max(60.0_f32));

        let render_aligned_leaf = |ui: &mut Ui, val_text: &str, val_color: Color32, italic: bool| {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0_f32;
                ui.allocate_ui_with_layout(
                    egui::vec2(key_w, 18.0_f32),
                    egui::Layout::left_to_right(Align::Min),
                    |ui| {
                        if filtering {
                            let key_job = highlighted_layout_job(
                                key,
                                needle,
                                FontId::new(theme::SMALL_TEXT, theme::font_medium()),
                                p.muted,
                                p.selection,
                                p,
                            );
                            ui.add(egui::Label::new(key_job).wrap());
                        } else {
                            ui.add(
                                egui::Label::new(
                                    design::medium(key, theme::SMALL_TEXT).color(p.muted),
                                )
                                .wrap(),
                            );
                        }
                    },
                );
                ui.label(
                    RichText::new(":")
                        .monospace()
                        .size(theme::SMALL_TEXT)
                        .color(colon_color),
                );
                if filtering {
                    let val_font = if italic {
                        FontId::new(theme::SMALL_TEXT, theme::font_italic())
                    } else {
                        FontId::monospace(theme::SMALL_TEXT)
                    };
                    let val_job = highlighted_layout_job(
                        val_text,
                        needle,
                        val_font,
                        val_color,
                        p.selection,
                        p,
                    );
                    ui.add(egui::Label::new(val_job).selectable(true).wrap());
                } else if italic {
                    ui.add(
                        egui::Label::new(
                            design::italic(val_text, theme::SMALL_TEXT).color(val_color),
                        )
                        .selectable(true)
                        .wrap(),
                    );
                } else {
                    ui.add(
                        egui::Label::new(
                            RichText::new(val_text)
                                .monospace()
                                .size(theme::SMALL_TEXT)
                                .color(val_color),
                        )
                        .selectable(true)
                        .wrap(),
                    );
                }
            });
        };

        match value {
            serde_json::Value::Object(map) => {
                if map.is_empty() {
                    render_aligned_leaf(ui, "{}", p.muted, false);
                } else {
                    let mut hdr = egui::CollapsingHeader::new(
                        design::semibold(
                            format!(
                                "{key}  ·  {}",
                                DisplayCounted(map.len(), "field", "fields")
                            ),
                            theme::SMALL_TEXT,
                        )
                        .color(p.text),
                    )
                    .id_salt(("param-obj", depth, key))
                    .default_open(depth < 2);
                    if let Some(open) = open_cmd {
                        hdr = hdr.open(Some(open));
                    }
                    hdr.show(ui, |ui| {
                        for (k, v) in map {
                            ui.push_id(k, |ui| {
                                entry(
                                    ui,
                                    k,
                                    v,
                                    depth + 1,
                                    needle,
                                    force_open,
                                    key_col_base,
                                    p,
                                    colon_color,
                                    match_nodes,
                                    cursor,
                                );
                            });
                        }
                    });
                    if let Some(end) = skip_end {
                        *cursor = end;
                    }
                }
            }
            serde_json::Value::Array(items) => {
                if items.is_empty() {
                    render_aligned_leaf(ui, "[]", p.muted, false);
                } else {
                    let mut hdr = egui::CollapsingHeader::new(
                        design::semibold(
                            format!(
                                "{key}  ·  {}",
                                DisplayCounted(items.len(), "item", "items")
                            ),
                            theme::SMALL_TEXT,
                        )
                        .color(p.text),
                    )
                    .id_salt(("param-arr", depth, key))
                    .default_open(depth < 1);
                    if let Some(open) = open_cmd {
                        hdr = hdr.open(Some(open));
                    }
                    hdr.show(ui, |ui| {
                        let mut idx_buf = StackStr::<24>::new();
                        for (i, v) in items.iter().enumerate() {
                            idx_buf.clear();
                            let _ = write!(idx_buf, "[{i}]");
                            ui.push_id(i, |ui| {
                                entry(
                                    ui,
                                    idx_buf.as_str(),
                                    v,
                                    depth + 1,
                                    needle,
                                    force_open,
                                    key_col_base,
                                    p,
                                    colon_color,
                                    match_nodes,
                                    cursor,
                                );
                            });
                        }
                    });
                    if let Some(end) = skip_end {
                        *cursor = end;
                    }
                }
            }
            serde_json::Value::Null => render_aligned_leaf(ui, "null", p.muted, true),
            serde_json::Value::Bool(b) => {
                render_aligned_leaf(ui, if *b { "true" } else { "false" }, p.ink(theme::BLUE), false)
            }
            serde_json::Value::Number(n) => {
                let mut buf = StackStr::<64>::new();
                if write!(buf, "{n}").is_ok() && !buf.overflowed {
                    render_aligned_leaf(ui, buf.as_str(), p.ink(p.amber), false);
                } else {
                    let s = n.to_string();
                    render_aligned_leaf(ui, &s, p.ink(p.amber), false);
                }
            }
            serde_json::Value::String(s) => {
                render_aligned_leaf(ui, s.as_str(), p.ink(theme::GREEN), false);
            }
        }
    }

    if filtering && total_hits == 0 {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new("No matching fields.")
                    .size(theme::SMALL_TEXT)
                    .color(p.muted),
            );
            if ui.small_button("Clear filter").clicked() {
                state.filter.clear();
                state_dirty = true;
            }
        });
    } else {
        let mut cursor = 0_usize;
        entry(
            ui,
            "Parameters",
            value,
            0,
            &needle,
            force_open,
            key_col_base,
            p,
            colon_color,
            filtering.then_some(match_nodes.as_slice()),
            &mut cursor,
        );
    }

    if state_dirty {
        ui.data_mut(|d| d.insert_temp(state_id, state));
    }
}

type Series = Vec<(String, Vec<Option<[f64; 2]>>)>;
#[derive(Clone, Copy, PartialEq)]
enum Layout { Table, Record, Plot }

#[derive(Clone, Copy, PartialEq, Eq)]
struct RowsMetaKey {
    rows_ptr: usize,
    rows_len: usize,
    sample_hash: u64,
}

#[derive(Clone, PartialEq, Eq)]
struct ColCacheKey {
    rows_ptr: usize,
    rows_len: usize,
    columns: usize,
    sample_hash: u64,
    has_header: bool,
    page: usize,
    indexed: bool,
    matches_len: usize,
    matches_hash: u64,
    font_scale_bits: u32,
    text_size_bits: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ColOrderLayoutKey {
    sorted_col: Option<usize>,
    avail_w_bits: u32,
    gutter_w_bits: u32,
}

#[derive(Clone, Default)]
struct ColLayoutCache {
    key: Option<ColCacheKey>,
    kinds: Vec<ColKind>,
    labels: Vec<String>,
    base_widths: Vec<f32>,
    layout_key: Option<ColOrderLayoutKey>,
    fields: Vec<usize>,
    widths: Vec<f32>,
    row_w: f32,
}

#[derive(Clone, Copy)]
struct PlotAxisBounds {
    min: [f64; 2],
    max: [f64; 2],
    scale: [f64; 2],
}

#[derive(Clone, Copy, Default)]
struct PlotSeriesStats {
    linear: Option<PlotAxisBounds>,
    log: Option<PlotAxisBounds>,
    total_finite: usize,
    non_positive_y: usize,
    missing: usize,
}

fn finalize_plot_bounds(mut min: [f64; 2], mut max: [f64; 2], log_y: bool) -> Option<PlotAxisBounds> {
    if !min[0].is_finite() || !min[1].is_finite() {
        return None;
    }
    // Normalize before subtracting so finite extreme values cannot overflow.
    let scale = [
        min[0].abs().max(max[0].abs()).max(1.0_f64),
        if log_y {
            1.0_f64
        } else {
            min[1].abs().max(max[1].abs()).max(1.0_f64)
        },
    ];
    for axis in 0..2 {
        min[axis] /= scale[axis];
        max[axis] /= scale[axis];
        let span = max[axis] - min[axis];
        if span.abs() < 1e-12_f64 {
            min[axis] -= 0.5_f64;
            max[axis] += 0.5_f64;
        } else {
            // Add ~5% range padding around data extrema so points sit cleanly inside the frame.
            let pad = span * 0.05_f64;
            let lo = min[axis] - pad;
            let hi = max[axis] + pad;
            if log_y && axis == 1 {
                let lo_clamped = lo.max(-307.0_f64).min(min[axis]);
                let hi_clamped = hi.min(307.0_f64).max(max[axis]);
                if lo_clamped.is_finite() && hi_clamped.is_finite() {
                    min[axis] = lo_clamped;
                    max[axis] = hi_clamped;
                }
            } else if (lo * scale[axis]).is_finite() && (hi * scale[axis]).is_finite() {
                min[axis] = lo;
                max[axis] = hi;
            }
        }
    }
    Some(PlotAxisBounds { min, max, scale })
}

fn compute_plot_series_stats(series: &[(String, Vec<Option<[f64; 2]>>)]) -> PlotSeriesStats {
    let mut lin_min = [f64::INFINITY; 2];
    let mut lin_max = [f64::NEG_INFINITY; 2];
    let mut log_min = [f64::INFINITY; 2];
    let mut log_max = [f64::NEG_INFINITY; 2];
    let mut total_finite = 0_usize;
    let mut non_positive_y = 0_usize;
    let mut missing = 0_usize;
    for (_, points) in series {
        for opt in points {
            let Some(point) = opt else {
                missing += 1;
                continue;
            };
            total_finite += 1;
            lin_min[0] = lin_min[0].min(point[0]);
            lin_max[0] = lin_max[0].max(point[0]);
            lin_min[1] = lin_min[1].min(point[1]);
            lin_max[1] = lin_max[1].max(point[1]);
            if point[1] <= 0.0_f64 {
                non_positive_y += 1;
            } else {
                let y_log = point[1].log10();
                if y_log.is_finite() {
                    log_min[0] = log_min[0].min(point[0]);
                    log_max[0] = log_max[0].max(point[0]);
                    log_min[1] = log_min[1].min(y_log);
                    log_max[1] = log_max[1].max(y_log);
                } else {
                    non_positive_y += 1;
                }
            }
        }
    }
    PlotSeriesStats {
        linear: finalize_plot_bounds(lin_min, lin_max, false),
        log: finalize_plot_bounds(log_min, log_max, true),
        total_finite,
        non_positive_y,
        missing,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PlotGeomKey {
    series_gen: u64,
    rect_bits: [u32; 4],
    pixels_bits: u32,
    x_range_bits: [u64; 2],
    y_range_bits: [u64; 2],
    log_y: bool,
}

#[derive(Clone, Default)]
struct PlotGeomCache {
    key: Option<PlotGeomKey>,
    polylines: Vec<(usize, Vec<egui::Pos2>)>,
    dots: Vec<(usize, egui::Pos2)>,
}

#[derive(Clone, Default)]
struct BlobHexCache {
    key: Option<(usize, usize, usize, usize)>,
    dump: String,
}

impl BlobHexCache {
    fn clear(&mut self) {
        self.key = None;
        self.dump.clear();
    }

    fn get_or_format(&mut self, raw_row: usize, col: usize, preview: &[u8]) -> &str {
        let key = (raw_row, col, preview.as_ptr() as usize, preview.len());
        if self.key != Some(key) {
            self.dump = format_blob_hex_lines(preview);
            self.key = Some(key);
        }
        &self.dump
    }
}

#[derive(Clone)]
struct PlotState {
    x_range: [f64; 2],
    y_range: [f64; 2],
    log_y: bool,
    series_filter: String,
    series_picker_open: bool,
    geom_cache: PlotGeomCache,
}

impl Default for PlotState {
    fn default() -> Self {
        Self {
            x_range: [0.0_f64, 1.0_f64],
            y_range: [0.0_f64, 1.0_f64],
            log_y: false,
            series_filter: String::new(),
            series_picker_open: false,
            geom_cache: PlotGeomCache::default(),
        }
    }
}

impl PlotState {
    fn reset_view(&mut self) {
        self.x_range = [0.0_f64, 1.0_f64];
        self.y_range = [0.0_f64, 1.0_f64];
    }

    fn is_transformed(&self) -> bool {
        self.x_range[0].abs() > 1e-6_f64
            || (self.x_range[1] - 1.0_f64).abs() > 1e-6_f64
            || self.y_range[0].abs() > 1e-6_f64
            || (self.y_range[1] - 1.0_f64).abs() > 1e-6_f64
    }

    fn zoom_display(&self) -> f64 {
        let sx = (self.x_range[1] - self.x_range[0]).abs().max(1e-9_f64);
        let sy = (self.y_range[1] - self.y_range[0]).abs().max(1e-9_f64);
        (1.0_f64 / sx).max(1.0_f64 / sy)
    }
}

const CELL_GALLEY_CACHE_CAP: usize = 1024;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct CellGalleyKey {
    row_i: usize,
    col: usize,
    width_bucket: u16,
    dark: bool,
    filter_rev: u64,
}

enum CellGalleyEntry {
    Single {
        galley: Arc<egui::Galley>,
        long_or_multi: bool,
    },
    Designator {
        pills: Vec<Arc<egui::Galley>>,
        overflow: Option<Arc<egui::Galley>>,
    },
}

#[derive(Default)]
struct CellGalleyCache {
    context: Option<(RowsMetaKey, bool, u32, u32, u64)>,
    tick: u64,
    entries: HashMap<CellGalleyKey, (u64, CellGalleyEntry)>,
}

impl CellGalleyCache {
    fn sync_context(&mut self, ctx: (RowsMetaKey, bool, u32, u32, u64), kinds_changed: bool) {
        if self.context != Some(ctx) || kinds_changed {
            self.entries.clear();
            self.tick = 0;
            self.context = Some(ctx);
        }
    }

    fn get_or_insert_with(
        &mut self,
        key: CellGalleyKey,
        build: impl FnOnce() -> CellGalleyEntry,
    ) -> &CellGalleyEntry {
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        if self.entries.contains_key(&key) {
            let slot = self.entries.get_mut(&key).expect("key checked");
            slot.0 = tick;
            return &slot.1;
        }
        if self.entries.len() >= CELL_GALLEY_CACHE_CAP {
            let mut ticks: Vec<u64> = self.entries.values().map(|(t, _)| *t).collect();
            let evict_n = CELL_GALLEY_CACHE_CAP / 4;
            let (_, nth, _) = ticks.select_nth_unstable(evict_n);
            let cutoff = *nth;
            self.entries.retain(|_, (t, _)| *t > cutoff);
            if self.entries.len() >= CELL_GALLEY_CACHE_CAP {
                self.entries.clear();
            }
        }
        let entry = build();
        self.entries.insert(key, (tick, entry));
        &self.entries.get(&key).expect("just inserted").1
    }
}

pub struct TableView {
    series: Series,
    series_stats: PlotSeriesStats,
    series_gen: u64,
    selection: Option<(RowsMetaKey, bool, Option<usize>, BTreeSet<usize>)>,
    rows_meta: Option<(RowsMetaKey, usize)>,
    layout: Layout,
    record: usize, // position in the current (possibly filtered) data rows
    selected_row: Option<usize>, // original index in `rows` (invariant across sort/filter/header)
    selected_col: Option<usize>, // focused column index (0..columns) for `record_sheet`
    scroll_to_selected: bool,
    active_match: usize,
    scroll_to_active: bool,
    header: bool,
    page: usize,
    x: Option<usize>,
    y: BTreeSet<usize>,
    initialized: bool,
    header_hint: Option<bool>,
    filter: String,
    filter_rev: u64,
    filter_header: Option<bool>,
    hosted_chrome: bool,
    order: RowOrder,
    unranked: usize,
    matches: Vec<usize>,
    col_cache: ColLayoutCache,
    cell_galley_cache: CellGalleyCache,
    declared_types: Vec<String>,
    plot_state: PlotState,
    expanded_blob: Option<(usize, usize)>,
    blob_hex_cache: BlobHexCache,
}
impl Default for TableView {
    fn default() -> Self {
        Self {
            series: Vec::new(),
            series_stats: PlotSeriesStats::default(),
            series_gen: 0,
            selection: None,
            rows_meta: None,
            layout: Layout::Table,
            record: 0,
            selected_row: None,
            selected_col: None,
            scroll_to_selected: false,
            active_match: 0,
            scroll_to_active: false,
            header: true,
            page: 0,
            x: None,
            y: BTreeSet::new(),
            initialized: false,
            header_hint: None,
            filter: String::new(),
            filter_rev: 0,
            filter_header: None,
            hosted_chrome: false,
            order: RowOrder::default(),
            unranked: 0,
            matches: Vec::new(),
            col_cache: ColLayoutCache::default(),
            cell_galley_cache: CellGalleyCache::default(),
            declared_types: Vec::new(),
            plot_state: PlotState::default(),
            expanded_blob: None,
            blob_hex_cache: BlobHexCache::default(),
        }
    }
}
fn number(cell: &str) -> Option<f64> {
    cell.trim().parse::<f64>().ok().filter(|v| v.is_finite())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ColKind {
    Numeric,
    Designator,
    CodeToken,
    Text,
}

fn is_numeric_cell(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() {
        return false;
    }
    if number(s).is_some() {
        return true;
    }
    let mut rest = s;
    for prefix in ["<=", ">=", "±", "$", "€", "£", "¥", "~", "<", ">", "+", "-"] {
        if let Some(after) = rest.strip_prefix(prefix) {
            rest = after.trim_start();
            break;
        }
    }
    if let Some(after) = rest.strip_prefix(['+', '-']) {
        rest = after;
    }
    let bytes = rest.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    let starts_num = bytes[0].is_ascii_digit()
        || (bytes[0] == b'.' && bytes.get(1).is_some_and(u8::is_ascii_digit));
    if !starts_num {
        return false;
    }
    let mut i = 0_usize;
    let mut saw_digit = false;
    let mut saw_dot = false;
    while i < bytes.len() {
        match bytes[i] {
            b'0'..=b'9' => {
                saw_digit = true;
                i += 1;
            }
            b'.' if !saw_dot => {
                saw_dot = true;
                i += 1;
            }
            b',' if saw_digit
                && !saw_dot
                && bytes.get(i + 1..i + 4).is_some_and(|g| {
                    g.len() == 3 && g.iter().all(u8::is_ascii_digit)
                }) =>
            {
                i += 1;
            }
            _ => break,
        }
    }
    if !saw_digit {
        return false;
    }
    if matches!(bytes.get(i).copied(), Some(b'e' | b'E')) {
        let mut exp_i = i + 1;
        if matches!(bytes.get(exp_i).copied(), Some(b'+' | b'-')) {
            exp_i += 1;
        }
        let exp_start = exp_i;
        while bytes.get(exp_i).is_some_and(u8::is_ascii_digit) {
            exp_i += 1;
        }
        if exp_i > exp_start {
            i = exp_i;
        }
    }
    let tail = rest[i..].trim();
    if tail.is_empty() {
        return true;
    }
    let mut tail_chars = 0_usize;
    for ch in tail.chars() {
        tail_chars += 1;
        if tail_chars > 6 || ch.is_whitespace() || ch.is_ascii_digit() {
            return false;
        }
    }
    true
}

fn is_designator_token(token: &str) -> bool {
    let t = token.trim();
    let bytes = t.as_bytes();
    if bytes.len() < 2 || bytes.len() > 10 {
        return false;
    }
    let mut i = 0_usize;
    while i < bytes.len() && bytes[i].is_ascii_uppercase() {
        i += 1;
    }
    if !(1..=4).contains(&i) {
        return false;
    }
    let digit_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let digits = i - digit_start;
    if !(1..=5).contains(&digits) {
        return false;
    }
    if i == bytes.len() {
        return true;
    }
    i + 1 == bytes.len() && bytes[i].is_ascii_uppercase()
}

fn is_designator_cell(raw: &str) -> bool {
    let s = raw.trim();
    if s.is_empty() || s.contains(['\n', '\r']) {
        return false;
    }
    let mut count = 0_usize;
    for part in s.split(|c: char| c == ',' || c.is_ascii_whitespace()) {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let ok = if let Some((a, b)) = p.split_once('-') {
            is_designator_token(a) && is_designator_token(b)
        } else {
            is_designator_token(p)
        };
        if !ok {
            return false;
        }
        count += 1;
    }
    count > 0
}

fn is_code_token_cell(raw: &str) -> bool {
    let s = raw.trim();
    let len = s.len();
    if !(2..=34).contains(&len) || s.chars().any(char::is_whitespace) {
        return false;
    }
    if !s
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/' | b'+'))
    {
        return false;
    }
    let has_digit = s.bytes().any(|b| b.is_ascii_digit());
    let has_sep = s.bytes().any(|b| matches!(b, b'-' | b'_'));
    let has_upper = s.bytes().any(|b| b.is_ascii_uppercase());
    (has_digit && (has_upper || has_sep))
        || (has_upper && has_sep)
        || (len <= 12 && s.bytes().all(|b| b.is_ascii_uppercase() || b == b'_'))
}

fn classify_column(
    data: &[Vec<String>],
    rich_data: Option<&[Vec<RichCell>]>,
    indexed: bool,
    matches: &[usize],
    page_start: usize,
    page_end: usize,
    col: usize,
) -> ColKind {
    let mut non_empty = 0_usize;
    let mut numeric_hits = 0_usize;
    let mut designator_hits = 0_usize;
    let mut code_hits = 0_usize;
    for pos in page_start..page_end {
        if non_empty >= 64 {
            break;
        }
        let i = if indexed { matches[pos] } else { pos };
        if matches!(
            rich_data.and_then(|rd| rd.get(i)).and_then(|r| r.get(col)),
            Some(RichCell::SqlNull | RichCell::SqlBlob { .. })
        ) {
            continue;
        }
        let raw = data[i].get(col).map(String::as_str).unwrap_or("").trim();
        if raw.is_empty() {
            continue;
        }
        non_empty += 1;
        if is_numeric_cell(raw) {
            numeric_hits += 1;
        }
        if is_designator_cell(raw) {
            designator_hits += 1;
        }
        if is_code_token_cell(raw) {
            code_hits += 1;
        }
    }
    if non_empty == 0 {
        ColKind::Text
    } else if designator_hits * 3 >= non_empty * 2 {
        ColKind::Designator
    } else if numeric_hits * 4 >= non_empty * 3 {
        ColKind::Numeric
    } else if code_hits * 3 >= non_empty * 2 {
        ColKind::CodeToken
    } else {
        ColKind::Text
    }
}

fn infer_empty_col_type(name: &str) -> &'static str {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return "text";
    }
    if matches!(
        lower.as_str(),
        "id" | "uid"
            | "gid"
            | "pid"
            | "pk"
            | "row_id"
            | "rowid"
            | "count"
            | "qty"
            | "quantity"
            | "index"
            | "idx"
            | "rank"
            | "age"
            | "year"
            | "month"
            | "day"
            | "port"
            | "step"
            | "epoch"
    ) || lower.ends_with("_id")
        || lower.ends_with("_count")
        || lower.ends_with("_qty")
        || lower.ends_with("_idx")
        || lower.starts_with("num_")
    {
        return "int";
    }
    if matches!(
        lower.as_str(),
        "price"
            | "amount"
            | "total"
            | "cost"
            | "rate"
            | "ratio"
            | "score"
            | "weight"
            | "mass"
            | "temp"
            | "temperature"
            | "voltage"
            | "current"
            | "power"
            | "freq"
            | "frequency"
            | "lat"
            | "lon"
            | "lng"
            | "x"
            | "y"
            | "z"
            | "min"
            | "max"
            | "avg"
            | "mean"
            | "std"
            | "sum"
            | "width"
            | "height"
            | "length"
            | "size"
            | "bytes"
            | "duration"
            | "latency"
            | "percent"
            | "pct"
            | "value"
            | "val"
    ) || lower.ends_with("_v")
        || lower.ends_with("_mv")
        || lower.ends_with("_a")
        || lower.ends_with("_ma")
        || lower.ends_with("_w")
        || lower.ends_with("_hz")
        || lower.ends_with("_mm")
        || lower.ends_with("_kg")
        || lower.ends_with("_ms")
        || lower.ends_with("_sec")
        || lower.ends_with("_pct")
        || lower.ends_with("_usd")
        || lower.ends_with("_bytes")
    {
        return "num";
    }
    if lower.starts_with("is_")
        || lower.starts_with("has_")
        || matches!(
            lower.as_str(),
            "enabled"
                | "active"
                | "flag"
                | "valid"
                | "ok"
                | "checked"
                | "deleted"
                | "archived"
        )
    {
        return "bool";
    }
    if matches!(
        lower.as_str(),
        "date" | "time" | "timestamp" | "datetime" | "created" | "updated" | "expires"
    ) || lower.ends_with("_at")
        || lower.ends_with("_date")
        || lower.ends_with("_time")
        || lower.ends_with("_ts")
    {
        return "time";
    }
    if matches!(
        lower.as_str(),
        "ref" | "refdes" | "designator" | "mpn" | "sku" | "code" | "uuid" | "guid" | "hash"
    ) || lower.ends_with("_code")
        || lower.ends_with("_key")
        || lower.ends_with("_uuid")
    {
        return "code";
    }
    "text"
}

fn schema_type_tone(ty: &str, p: theme::Palette) -> Color32 {
    let u = ty.trim().to_ascii_uppercase();
    if u.contains("INT")
        || u.contains("REAL")
        || u.contains("FLOAT")
        || u.contains("DOUBLE")
        || u.contains("DEC")
        || u.contains("NUM")
    {
        p.blue
    } else if u.contains("BOOL") {
        p.purple
    } else if u.contains("TIME") || u.contains("DATE") || u.contains("CODE") || u.contains("BLOB")
    {
        p.amber
    } else {
        p.muted
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_pill_with_galley(
    painter: &egui::Painter,
    left_x: f32,
    center_y: f32,
    galley: Arc<egui::Galley>,
    fill: Color32,
    stroke: Color32,
    fg: Color32,
    max_w: f32,
) -> f32 {
    let size = egui::vec2(
        (galley.size().x + 11.0_f32).min(max_w.max(24.0_f32)),
        (galley.size().y + 4.0_f32).clamp(17.0_f32, 20.0_f32),
    );
    let rect = egui::Rect::from_min_size(
        egui::pos2(left_x, center_y - size.y * 0.5_f32),
        size,
    );
    painter.rect_filled(rect, 4, fill);
    painter.rect_stroke(
        rect,
        4,
        Stroke::new(0.75_f32, stroke),
        egui::StrokeKind::Inside,
    );
    let text_pos = egui::pos2(
        rect.left() + 5.5_f32,
        rect.center().y - galley.size().y * 0.5_f32,
    );
    painter.galley(text_pos, galley, fg);
    size.x
}

#[allow(clippy::too_many_arguments)]
fn paint_inline_pill_at(
    painter: &egui::Painter,
    left_x: f32,
    center_y: f32,
    text: &str,
    font: FontId,
    fill: Color32,
    stroke: Color32,
    fg: Color32,
    max_w: f32,
    highlight: Option<(&str, Color32, theme::Palette)>,
) -> f32 {
    let inner_max = (max_w - 12.0_f32).max(18.0_f32);
    let mut job = if let Some((needle, hl_bg, p)) = highlight.filter(|(n, _, _)| !n.is_empty()) {
        highlighted_layout_job(text, needle, font, fg, hl_bg, p)
    } else {
        egui::text::LayoutJob::simple_singleline(text.to_owned(), font, fg)
    };
    job.wrap.max_width = inner_max;
    job.wrap.max_rows = 1;
    let galley = painter.layout_job(job);
    paint_pill_with_galley(painter, left_x, center_y, galley, fill, stroke, fg, max_w)
}

fn telemetry_pill(ui: &mut Ui, text: &str, color: Color32, p: theme::Palette) {
    egui::Frame::new()
        .fill(p.plinth)
        .stroke(Stroke::new(0.75_f32, p.hairline))
        .corner_radius(5)
        .inner_margin(egui::Margin::symmetric(7, 2))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(design::mono_bold(text, 11.5_f32).color(color))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .selectable(false),
            );
        });
}

fn paint_sql_null_badge(ui: &mut Ui, p: theme::Palette, max_w: f32) {
    let mut job = egui::text::LayoutJob::default();
    job.append(
        "NULL",
        0.0_f32,
        egui::TextFormat {
            font_id: FontId::new(11.0_f32, theme::font_italic()),
            color: p.muted,
            ..Default::default()
        },
    );
    job.wrap.max_width = (max_w - 10.0_f32).max(16.0_f32);
    job.wrap.max_rows = 1;
    let galley = ui.painter().layout_job(job);
    let size = egui::vec2(
        (galley.size().x + 10.0_f32).min(max_w.max(24.0_f32)),
        (galley.size().y + 3.0_f32).clamp(16.0_f32, 19.0_f32),
    );
    let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
    ui.painter()
        .rect_filled(rect, 4, p.plinth.gamma_multiply(0.92_f32));
    ui.painter().rect_stroke(
        rect,
        4,
        Stroke::new(0.75_f32, p.hairline.gamma_multiply(0.9_f32)),
        egui::StrokeKind::Inside,
    );
    let pos = egui::pos2(
        rect.left() + 5.0_f32,
        rect.center().y - galley.size().y * 0.5_f32,
    );
    ui.painter().galley(pos, galley, p.muted);
}

fn format_blob_hex_lines(preview: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let lines = preview.len().div_ceil(16);
    let mut out = String::with_capacity(lines.saturating_mul(79));
    for (line_idx, chunk) in preview.chunks(16).enumerate() {
        let offset = line_idx * 16;
        let _ = write!(out, "{offset:08x}  ");
        for i in 0..16 {
            if i == 8 {
                out.push(' ');
            }
            if let Some(&b) = chunk.get(i) {
                out.push(HEX[(b >> 4) as usize] as char);
                out.push(HEX[(b & 0x0f) as usize] as char);
                out.push(' ');
            } else {
                out.push_str("   ");
            }
        }
        out.push_str(" |");
        for &b in chunk {
            let ch = if (0x20..=0x7e).contains(&b) {
                b as char
            } else {
                '.'
            };
            out.push(ch);
        }
        out.push('|');
        if (line_idx + 1) * 16 < preview.len() {
            out.push('\n');
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn render_blob_hex_preview(
    ui: &mut Ui,
    title: &str,
    raw_row: usize,
    col: usize,
    total_bytes: usize,
    preview: &[u8],
    hex_cache: &mut BlobHexCache,
    p: theme::Palette,
    dark: bool,
    on_close: Option<&mut bool>,
) {
    let frame_resp = egui::Frame::new()
        .fill(p.field)
        .stroke(Stroke::new(1.0_f32, p.accent.gamma_multiply(0.45_f32)))
        .corner_radius(6)
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width().max(1.0_f32));
            ui.horizontal_wrapped(|ui| {
                ui.label(design::semibold(title, theme::SMALL_TEXT).color(p.ink(p.accent)));
                let mut pill_buf = StackStr::<32>::new();
                let _ = write!(pill_buf, "BLOB · {}", DisplayByteSize(total_bytes));
                telemetry_pill(ui, pill_buf.as_str(), p.ink(theme::BLUE), p);
                if preview.len() < total_bytes {
                    ui.label(
                        RichText::new(format!(
                            "showing first {} of {}",
                            DisplayByteSize(preview.len()),
                            DisplayByteSize(total_bytes)
                        ))
                        .size(11.5_f32)
                        .color(p.muted),
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if let Some(close_flag) = on_close {
                        if ui
                            .small_button("×")
                            .on_hover_text("Close BLOB hex preview")
                            .clicked()
                        {
                            *close_flag = true;
                        }
                    }
                    if ui
                        .small_button("Copy hex")
                        .on_hover_text("Copy raw hexadecimal bytes")
                        .clicked()
                    {
                        ui.ctx().copy_text(hex::encode(preview));
                    }
                });
            });
            ui.add_space(4.0_f32);
            if preview.is_empty() {
                ui.label(
                    RichText::new("(0 bytes)")
                        .monospace()
                        .size(11.5_f32)
                        .color(p.muted),
                );
            } else {
                let dump = hex_cache.get_or_format(raw_row, col, preview);
                egui::ScrollArea::both()
                    .id_salt(("blob-hex-dump", title, total_bytes))
                    .max_height(152.0_f32)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(dump)
                                    .monospace()
                                    .size(11.5_f32)
                                    .color(p.text),
                            )
                            .selectable(true)
                            .wrap_mode(egui::TextWrapMode::Extend),
                        );
                    });
            }
        });
    design::specimen_card_chrome(
        ui.painter(),
        frame_resp.response.rect,
        6.0_f32,
        Some(theme::BLUE),
        p,
        dark,
    );
}

fn rows_sample_hash(rows: &[Vec<String>]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    rows.len().hash(&mut h);
    let sample_indices = [0_usize, rows.len() / 2, rows.len().saturating_sub(1)];
    for &idx in &sample_indices {
        if let Some(row) = rows.get(idx) {
            row.len().hash(&mut h);
            for cell in row.iter().take(8) {
                cell.hash(&mut h);
            }
        }
    }
    h.finish()
}

fn matches_sample_hash(matches: &[usize], page_start: usize, page_end: usize) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    matches.len().hash(&mut h);
    page_start.hash(&mut h);
    page_end.hash(&mut h);
    for idx in [
        page_start,
        page_start + page_end.saturating_sub(page_start) / 2,
        page_end.saturating_sub(1),
    ] {
        matches.get(idx).hash(&mut h);
    }
    h.finish()
}

const TABLE_PAGE: usize = 200;

fn compact_mode_tab(ui: &mut Ui, active: bool, label: &str, p: theme::Palette) -> egui::Response {
    let fill = if active { p.selection } else { Color32::TRANSPARENT };
    let fg = if active {
        p.ink_on(p.accent, fill)
    } else {
        p.muted
    };
    let rt = if active {
        design::semibold(label, 12.0_f32).color(fg)
    } else {
        design::medium(label, 12.0_f32).color(fg)
    };
    let btn = egui::Button::new(rt)
        .small()
        .fill(fill)
        .stroke(if active {
            Stroke::new(0.75_f32, fg.gamma_multiply(0.45_f32))
        } else {
            Stroke::NONE
        })
        .frame_when_inactive(active)
        .corner_radius(4);
    ui.add(btn).on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn series_legend_toggle(
    ui: &mut Ui,
    enabled: bool,
    dot_color: Color32,
    short: &str,
    full: &str,
    p: theme::Palette,
) -> bool {
    let font = if enabled {
        FontId::new(12.0_f32, theme::font_medium())
    } else {
        FontId::proportional(12.0_f32)
    };
    let chip_fill = if enabled {
        dot_color.gamma_multiply(if p.dark { 0.14_f32 } else { 0.10_f32 })
    } else {
        Color32::TRANSPARENT
    };
    let text_col = if enabled {
        p.ink_on(dot_color, chip_fill)
    } else {
        p.muted
    };
    let galley = ui
        .painter()
        .layout_no_wrap(short.to_owned(), font, text_col);
    let size = egui::vec2(galley.size().x + 22.0_f32, 20.0_f32);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    let resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let bg = if resp.hovered() {
            if enabled {
                dot_color.gamma_multiply(if p.dark { 0.22_f32 } else { 0.16_f32 })
            } else {
                p.hover
            }
        } else {
            chip_fill
        };
        if bg != Color32::TRANSPARENT {
            painter.rect_filled(rect, 4.0_f32, bg);
        }
        if enabled {
            painter.rect_stroke(
                rect,
                4.0_f32,
                Stroke::new(0.75_f32, dot_color.gamma_multiply(0.42_f32)),
                egui::StrokeKind::Inside,
            );
        } else if resp.hovered() {
            painter.rect_stroke(
                rect,
                4.0_f32,
                Stroke::new(0.75_f32, p.hairline),
                egui::StrokeKind::Inside,
            );
        }
        let dot_center = egui::pos2(rect.left() + 8.5_f32, rect.center().y);
        if enabled {
            painter.circle_filled(dot_center, 3.8_f32, dot_color);
        } else {
            painter.circle_stroke(
                dot_center,
                3.4_f32,
                Stroke::new(1.2_f32, p.muted.gamma_multiply(0.70_f32)),
            );
        }
        let text_pos = egui::pos2(
            rect.left() + 16.0_f32,
            rect.center().y - galley.size().y * 0.5_f32,
        );
        painter.galley(text_pos, galley, text_col);
    }
    if short != full {
        on_hover_text_lazy(resp, || {
            format!(
                "{full}\nClick to {}",
                if enabled { "hide series" } else { "plot series" }
            )
        })
        .clicked()
    } else {
        resp.on_hover_text(if enabled {
            "Click to hide series"
        } else {
            "Click to plot series"
        })
        .clicked()
    }
}

impl TableView {
    pub fn with_header(header: Option<bool>) -> Self {
        Self {
            header_hint: header,
            ..Self::default()
        }
    }

    pub(crate) fn set_filter(&mut self, query: String) {
        if self.filter != query {
            self.filter = query;
            self.filter_rev = self.filter_rev.wrapping_add(1);
            self.filter_header = None;
            self.active_match = 0;
            self.scroll_to_active = !self.filter.trim().is_empty();
        }
    }

    pub(crate) fn sync_declared_types<'a>(
        &mut self,
        types: impl ExactSizeIterator<Item = &'a str> + Clone,
    ) {
        let same = self.declared_types.len() == types.len()
            && self
                .declared_types
                .iter()
                .zip(types.clone())
                .all(|(a, b)| a == b);
        if !same {
            self.declared_types.clear();
            self.declared_types.extend(types.map(str::to_owned));
        }
    }

    pub(crate) fn find_next(&mut self, rows: &[Vec<String>]) {
        self.step_match(rows, true);
    }

    pub(crate) fn find_prev(&mut self, rows: &[Vec<String>]) {
        self.step_match(rows, false);
    }

    fn resolved_has_header(&self, rows: &[Vec<String>]) -> bool {
        if self.initialized {
            self.header
        } else {
            self.header_hint.unwrap_or_else(|| {
                rows.first()
                    .is_some_and(|r| r.iter().any(|v| number(v).is_none()))
            })
        }
    }

    fn step_match(&mut self, rows: &[Vec<String>], forward: bool) {
        if self.filter.trim().is_empty() {
            return;
        }
        let has_header = self.resolved_has_header(rows);
        let header_offset = usize::from(has_header).min(rows.len());
        let data = &rows[header_offset..];
        if self.filter_header != Some(has_header) {
            self.sync_index(data, has_header, header_offset);
        }
        let total = self.matches.len().min(data.len());
        if total == 0 {
            self.active_match = 0;
            self.scroll_to_active = false;
            return;
        }
        let cur = self.active_match.min(total - 1);
        self.active_match = if forward {
            (cur + 1) % total
        } else if cur == 0 {
            total - 1
        } else {
            cur - 1
        };
        self.record = self.active_match;
        self.page = self.active_match / TABLE_PAGE;
        self.scroll_to_active = true;
    }

    pub fn set_hosted_chrome(&mut self, hosted: bool) {
        self.hosted_chrome = hosted;
    }

    pub fn has_header(&self) -> bool {
        self.header
    }

    pub fn filter_match_count(&self, rows: &[Vec<String>]) -> Option<(usize, usize)> {
        let needle = self.filter.trim();
        if needle.is_empty() {
            return None;
        }
        let has_header = self.resolved_has_header(rows);
        let header_offset = usize::from(has_header).min(rows.len());
        let data = &rows[header_offset..];
        let matched = if self.filter_header == Some(has_header) {
            self.matches.len().min(data.len())
        } else {
            let needle_lower = needle.to_lowercase();
            data.iter()
                .filter(|row| row.iter().any(|cell| contains_ignore_case(cell, &needle_lower)))
                .count()
        };
        if matched == 0 {
            Some((0, 0))
        } else {
            let cur = self.active_match.min(matched - 1) + 1;
            Some((cur, matched))
        }
    }

    fn result_position(&self, data_idx: usize, indexed: bool, data_len: usize) -> Option<usize> {
        if data_idx >= data_len {
            return None;
        }
        if indexed {
            self.matches.iter().position(|&idx| idx == data_idx)
        } else {
            Some(data_idx)
        }
    }

    fn sync_index(&mut self, data: &[Vec<String>], has_header: bool, header_offset: usize) {
        let filtered = !self.filter.trim().is_empty();
        let indexed = filtered || self.order.column.is_some();
        self.matches.clear();
        if filtered {
            let needle = self.filter.trim().to_lowercase();
            self.matches.extend(data.iter().enumerate().filter_map(|(i, row)| {
                row.iter()
                    .any(|cell| contains_ignore_case(cell, &needle))
                    .then_some(i)
            }));
        } else if indexed {
            self.matches.extend(0..data.len());
        }
        self.unranked = self.order.apply(&mut self.matches, data);
        self.filter_header = Some(has_header);

        if filtered {
            if self.matches.is_empty() || self.active_match >= self.matches.len() {
                self.active_match = 0;
            }
        } else {
            self.active_match = 0;
            self.scroll_to_active = false;
        }

        // Preserve selected row identity across sort, filter, and header toggles.
        let preserved_pos = self
            .selected_row
            .and_then(|raw| raw.checked_sub(header_offset))
            .and_then(|data_idx| self.result_position(data_idx, indexed, data.len()));
        if filtered && self.scroll_to_active && !self.matches.is_empty() {
            self.record = self.active_match;
            self.page = self.active_match / TABLE_PAGE;
        } else if let Some(pos) = preserved_pos {
            self.record = pos;
            self.page = pos / TABLE_PAGE;
            self.scroll_to_selected = true;
        } else {
            self.page = 0;
            self.record = 0;
        }
    }

    pub fn ui(&mut self, ui: &mut Ui, rows: &[Vec<String>]) {
        if !self.declared_types.is_empty() {
            self.declared_types.clear();
        }
        self.ui_inner(ui, rows, None, true);
    }

    pub(crate) fn ui_rich(
        &mut self,
        ui: &mut Ui,
        rows: &[Vec<String>],
        rich_rows: &[Vec<RichCell>],
        show_header_toggle: bool,
    ) {
        self.ui_inner(ui, rows, Some(rich_rows), show_header_toggle);
    }

    fn ui_inner(
        &mut self,
        ui: &mut Ui,
        rows: &[Vec<String>],
        rich_rows: Option<&[Vec<RichCell>]>,
        show_header_toggle: bool,
    ) {
        let dark = ui.visuals().dark_mode;
        let p = theme::palette(ui);
        let sample_hash = rows_sample_hash(rows);
        let meta_key = RowsMetaKey {
            rows_ptr: rows.as_ptr() as usize,
            rows_len: rows.len(),
            sample_hash,
        };
        let columns = match self.rows_meta {
            Some((cached_key, cached_cols)) if cached_key == meta_key => cached_cols,
            prev => {
                if prev.is_some() {
                    self.filter_header = None;
                }
                let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
                self.rows_meta = Some((meta_key, cols));
                cols
            }
        };
        if !self.initialized {
            self.header = self.header_hint.unwrap_or_else(|| {
                rows.first()
                    .is_some_and(|r| r.iter().any(|v| number(v).is_none()))
            });
            let numeric: Vec<_> = (0..columns)
                .filter(|&c| {
                    rows.iter()
                        .skip(usize::from(self.header))
                        .any(|r| r.get(c).and_then(|v| number(v)).is_some())
                })
                .collect();
            self.x = numeric.first().copied();
            self.y.extend(numeric.iter().skip(1).copied());
            if self.y.is_empty() {
                self.y.extend(numeric);
                self.x = None;
            }
            self.initialized = true;
        }
        if self.selected_row.is_some_and(|raw| raw >= rows.len()) {
            self.selected_row = None;
            self.selected_col = None;
        }
        if self.selected_col.is_some_and(|c| c >= columns) {
            self.selected_col = None;
        }
        if let Some((b_row, b_col)) = self.expanded_blob {
            let valid = rich_rows
                .and_then(|rr| rr.get(b_row))
                .and_then(|r| r.get(b_col))
                .is_some_and(|cell| matches!(cell, RichCell::SqlBlob { .. }));
            if !valid {
                self.expanded_blob = None;
                self.blob_hex_cache.clear();
            }
        } else if self.blob_hex_cache.key.is_some() {
            self.blob_hex_cache.clear();
        }
        // Keep filter/sort index synchronized before rendering the single 28px hairline bar
        // so pagination & record steppers reflect accurate counts immediately.
        let initial_header_offset = usize::from(self.header).min(rows.len());
        let initial_data = &rows[initial_header_offset..];
        if self.layout != Layout::Plot && self.filter_header != Some(self.header) {
            self.sync_index(initial_data, self.header, initial_header_offset);
        }
        let bar_has_header = self.header;
        let bar_label = |c: usize| column_label(rows, bar_has_header, c).into_owned();
        let bar_filtered = !self.filter.trim().is_empty();
        let bar_indexed = bar_filtered || self.order.column.is_some();
        let bar_count = if bar_indexed {
            self.matches.len()
        } else {
            initial_data.len()
        };
        let bar_pages = bar_count.div_ceil(TABLE_PAGE).max(1);
        self.page = self.page.min(bar_pages.saturating_sub(1));
        if bar_count > 0 {
            self.record = self.record.min(bar_count.saturating_sub(1));
        } else {
            self.record = 0;
        }

        let mut filter_changed = false;
        let mut reordered = false;
        let hosted_chrome = self.hosted_chrome;
        // When hosted by ViewerShell / Artifacts switcher bar, the host `[🔍]` Find overlay
        // owns search/filter (`ViewCommand::Find` -> `set_filter`); never duplicate `[Filter…]`.
        let show_inline_filter = !hosted_chrome;
        let bar_resp = egui::Frame::new()
            .fill(p.panel)
            .inner_margin(egui::Margin {
                left: 10,
                right: 10,
                top: 3,
                bottom: 3,
            })
            .show(ui, |ui| {
                let avail_bar_w = ui.available_width().max(1.0_f32);
                ui.set_width(avail_bar_w);
                ui.spacing_mut().interact_size.y = 22.0_f32;
                ui.spacing_mut().button_padding = egui::vec2(6.0_f32, 2.0_f32);
                ui.spacing_mut().item_spacing = egui::vec2(4.0_f32, 3.0_f32);

                let render_left = |ui: &mut Ui,
                                   layout: &mut Layout,
                                   header: &mut bool,
                                   order: &mut RowOrder,
                                   scroll_to_selected: &mut bool,
                                   selected_row: Option<usize>,
                                   unranked: usize,
                                   reordered: &mut bool| {
                    let prev_layout = *layout;
                    // When hosted under an active `[Table]` switcher tab, omit the duplicate
                    // active `[Table]` pill in `Layout::Table`; show a quiet `← Table` return
                    // button when inspecting `Record` or `Plot`.
                    if !hosted_chrome || *layout != Layout::Table {
                        let table_lbl = if hosted_chrome { "← Table" } else { "Table" };
                        if compact_mode_tab(ui, *layout == Layout::Table, table_lbl, p)
                            .on_hover_text("Return to tabular grid view")
                            .clicked()
                        {
                            *layout = Layout::Table;
                        }
                    }
                if compact_mode_tab(ui, *layout == Layout::Record, "Record", p)
                    .on_hover_text("Read one row with its column names and copy individual fields")
                    .clicked()
                {
                    *layout = Layout::Record;
                }
                if compact_mode_tab(ui, *layout == Layout::Plot, "Plot", p).clicked() {
                    *layout = Layout::Plot;
                }
                if prev_layout == Layout::Record
                    && *layout == Layout::Table
                    && selected_row.is_some()
                {
                    *scroll_to_selected = true;
                }
                if show_header_toggle {
                    ui.separator();
                    let hdr_active = *header;
                    let fill = if hdr_active {
                        p.plinth
                    } else {
                        Color32::TRANSPARENT
                    };
                    let fg = if hdr_active { p.text } else { p.muted };
                    let hdr_label = if avail_bar_w < 460.0_f32 { "Hdr" } else { "Headers" };
                    let hdr_rt = if hdr_active {
                        design::semibold(hdr_label, 11.5_f32).color(fg)
                    } else {
                        design::medium(hdr_label, 11.5_f32).color(fg)
                    };
                    if ui
                        .add(
                            egui::Button::new(hdr_rt)
                                .small()
                                .fill(fill)
                                .stroke(if hdr_active {
                                    Stroke::new(0.75_f32, p.hairline)
                                } else {
                                    Stroke::NONE
                                })
                                .frame_when_inactive(hdr_active)
                                .corner_radius(4),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Toggle whether first row is column headers")
                        .clicked()
                    {
                        *header = !*header;
                    }
                }
                if *layout != Layout::Plot {
                    ui.separator();
                    *reordered |= order.controls(ui, columns, &bar_label, unranked);
                }
            };

            let render_right_plot_ltr =
                |ui: &mut Ui, x: &mut Option<usize>, y: &mut BTreeSet<usize>, picker_open: &mut bool| {
                    ui.label(design::semibold("X", 11.5_f32).color(p.muted));
                    let combo_w = ui.available_width().clamp(84.0_f32, 155.0_f32);
                    let selected_x_text = x
                        .map(|c| column_label(rows, bar_has_header, c))
                        .unwrap_or(Cow::Borrowed("Row number"));
                    egui::ComboBox::from_id_salt("plot-x")
                        .width(combo_w)
                        .truncate()
                        .selected_text(selected_x_text.as_ref())
                        .show_ui(ui, |ui| {
                            ui.selectable_value(x, None, "Row number");
                            for c in 0..columns {
                                let full = column_label(rows, bar_has_header, c);
                                let short = truncate_inline_cow(&full, 34);
                                let resp = ui.selectable_value(x, Some(c), short.as_ref());
                                if short.as_ref() != full.as_ref() {
                                    on_hover_text_lazy(resp, || full.into_owned());
                                }
                            }
                        });
                    if columns > 8 {
                        let arrow = if *picker_open { "▾" } else { "▸" };
                        if ui
                            .small_button(format!("Series ({}/{}) {arrow}", y.len(), columns))
                            .on_hover_text("Show or hide searchable series selector")
                            .clicked()
                        {
                            *picker_open = !*picker_open;
                        }
                        if ui.small_button("All").clicked() {
                            y.extend(0..columns);
                        }
                        if ui.small_button("None").clicked() {
                            y.clear();
                        }
                    }
                };

            let single_row_min_w = if self.layout == Layout::Plot {
                if columns > 8 { 580.0_f32 } else { 440.0_f32 }
            } else {
                let mut w = if show_inline_filter {
                    396.0_f32
                } else {
                    220.0_f32
                };
                if show_header_toggle {
                    w += 64.0_f32;
                }
                if self.order.column.is_some() {
                    w += 108.0_f32;
                }
                if show_inline_filter && bar_filtered {
                    w += 68.0_f32;
                }
                if (self.layout == Layout::Table && bar_pages > 1)
                    || (self.layout == Layout::Record && bar_count > 0)
                {
                    w += 96.0_f32;
                }
                w
            };
            if avail_bar_w >= single_row_min_w {
                let active_layout = self.layout;
                let mut next_layout = self.layout;
                egui::Sides::new()
                    .height(24.0_f32)
                    .spacing(8.0_f32)
                    .shrink_left()
                    .show(
                        ui,
                        |ui| {
                            render_left(
                                ui,
                                &mut next_layout,
                                &mut self.header,
                                &mut self.order,
                                &mut self.scroll_to_selected,
                                self.selected_row,
                                self.unranked,
                                &mut reordered,
                            );
                        },
                        |ui| {
                            if active_layout == Layout::Plot {
                                // Right-to-left order inside Sides right side
                                if columns > 8 {
                                    if ui.small_button("None").clicked() {
                                        self.y.clear();
                                    }
                                    if ui.small_button("All").clicked() {
                                        self.y.extend(0..columns);
                                    }
                                    let arrow = if self.plot_state.series_picker_open {
                                        "▾"
                                    } else {
                                        "▸"
                                    };
                                    if ui
                                        .small_button(format!(
                                            "Series ({}/{}) {arrow}",
                                            self.y.len(),
                                            columns
                                        ))
                                        .on_hover_text("Show or hide searchable series selector")
                                        .clicked()
                                    {
                                        self.plot_state.series_picker_open =
                                            !self.plot_state.series_picker_open;
                                    }
                                }
                                let combo_w = if columns > 8 { 130.0_f32 } else { 155.0_f32 };
                                let selected_x_text = self
                                    .x
                                    .map(|c| column_label(rows, bar_has_header, c))
                                    .unwrap_or(Cow::Borrowed("Row number"));
                                egui::ComboBox::from_id_salt("plot-x")
                                    .width(combo_w)
                                    .truncate()
                                    .selected_text(selected_x_text.as_ref())
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(&mut self.x, None, "Row number");
                                        for c in 0..columns {
                                            let full = column_label(rows, bar_has_header, c);
                                            let short = truncate_inline_cow(&full, 34);
                                            let resp = ui.selectable_value(
                                                &mut self.x,
                                                Some(c),
                                                short.as_ref(),
                                            );
                                            if short.as_ref() != full.as_ref() {
                                                on_hover_text_lazy(resp, || full.into_owned());
                                            }
                                        }
                                    });
                                ui.label(design::semibold("X", 11.5_f32).color(p.muted))
                                    .on_hover_text(if bar_indexed {
                                        "Horizontal axis (plot uses all loaded rows in file order)"
                                    } else {
                                        "Horizontal axis"
                                    });
                            } else {
                                // Right-to-left order: pagination/record stepper at far right, then Filter
                                if active_layout == Layout::Table && bar_pages > 1 {
                                    let page_start = self.page.saturating_mul(TABLE_PAGE);
                                    let page_end = self
                                        .page
                                        .saturating_add(1)
                                        .saturating_mul(TABLE_PAGE)
                                        .min(bar_count);
                                    if ui
                                        .add_enabled(
                                            self.page + 1 < bar_pages,
                                            egui::Button::new(RichText::new("▶").size(11.0_f32))
                                                .small(),
                                        )
                                        .on_hover_text("Next page")
                                        .clicked()
                                    {
                                        self.page = self.page.saturating_add(1);
                                        if self.selected_row.is_none() {
                                            self.record = self.page.saturating_mul(TABLE_PAGE);
                                        }
                                    }
                                    let page_lbl_resp = ui.label(
                                        design::mono_bold(
                                            format!(
                                                "{}/{}",
                                                DisplayCount(self.page + 1),
                                                DisplayCount(bar_pages)
                                            ),
                                            11.5_f32,
                                        )
                                        .color(p.text),
                                    );
                                    on_hover_text_lazy(page_lbl_resp, || {
                                        format!(
                                            "Rows {}–{} of {}",
                                            DisplayCount(page_start.saturating_add(1)),
                                            DisplayCount(page_end),
                                            DisplayCount(bar_count)
                                        )
                                    });
                                    if ui
                                        .add_enabled(
                                            self.page > 0,
                                            egui::Button::new(RichText::new("◀").size(11.0_f32))
                                                .small(),
                                        )
                                        .on_hover_text("Previous page")
                                        .clicked()
                                    {
                                        self.page = self.page.saturating_sub(1);
                                        if self.selected_row.is_none() {
                                            self.record = self.page.saturating_mul(TABLE_PAGE);
                                        }
                                    }
                                    if show_inline_filter {
                                        ui.separator();
                                    }
                                } else if active_layout == Layout::Record && bar_count > 0 {
                                    let prev_record = self.record;
                                    if ui
                                        .add_enabled(
                                            self.record + 1 < bar_count,
                                            egui::Button::new(RichText::new("▶").size(11.0_f32))
                                                .small(),
                                        )
                                        .on_hover_text("Next record (↓)")
                                        .clicked()
                                    {
                                        self.record = self.record.saturating_add(1);
                                    }
                                    ui.label(
                                        design::mono_bold(
                                            format!("/{}", DisplayCount(bar_count)),
                                            11.5_f32,
                                        )
                                        .color(p.muted),
                                    );
                                    let mut position = self.record.saturating_add(1);
                                    ui.add(
                                        egui::DragValue::new(&mut position)
                                            .range(1..=bar_count),
                                    )
                                    .on_hover_text("Jump to a record in current results");
                                    self.record = position.saturating_sub(1);
                                    if ui
                                        .add_enabled(
                                            self.record > 0,
                                            egui::Button::new(RichText::new("◀").size(11.0_f32))
                                                .small(),
                                        )
                                        .on_hover_text("Previous record (↑)")
                                        .clicked()
                                    {
                                        self.record = self.record.saturating_sub(1);
                                    }
                                    if bar_filtered && self.record != prev_record {
                                        self.active_match = self.record;
                                    }
                                    if show_inline_filter {
                                        ui.separator();
                                    }
                                }
                                if show_inline_filter {
                                    if bar_filtered {
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    RichText::new("×").size(12.0_f32).color(p.muted),
                                                )
                                                .small()
                                                .frame(false),
                                            )
                                            .on_hover_text("Clear filter")
                                            .clicked()
                                        {
                                            self.filter.clear();
                                            filter_changed = true;
                                        }
                                        let filter_lbl_resp = ui.label(
                                            design::mono_bold(
                                                format!(
                                                    "{}/{}",
                                                    DisplayCount(bar_count),
                                                    DisplayCount(initial_data.len())
                                                ),
                                                11.0_f32,
                                            )
                                            .color(p.accent),
                                        );
                                        on_hover_text_lazy(filter_lbl_resp, || {
                                            format!(
                                                "Matched {} of {} rows",
                                                DisplayCount(bar_count),
                                                DisplayCount(initial_data.len())
                                            )
                                        });
                                    }
                                    let filter_w = if avail_bar_w < 540.0_f32 {
                                        118.0_f32
                                    } else {
                                        140.0_f32
                                    };
                                    filter_changed |= ui
                                        .add(
                                            egui::TextEdit::singleline(&mut self.filter)
                                                .id(ui.make_persistent_id("data-view-inline-filter"))
                                                .hint_text("Filter…")
                                                .font(FontId::proportional(12.0_f32))
                                                .desired_width(filter_w),
                                        )
                                        .changed();
                                }
                            }
                        },
                    );
                self.layout = next_layout;
            } else {
                ui.horizontal_wrapped(|ui| {
                    render_left(
                        ui,
                        &mut self.layout,
                        &mut self.header,
                        &mut self.order,
                        &mut self.scroll_to_selected,
                        self.selected_row,
                        self.unranked,
                        &mut reordered,
                    );
                    if self.layout == Layout::Plot {
                        ui.separator();
                        render_right_plot_ltr(
                            ui,
                            &mut self.x,
                            &mut self.y,
                            &mut self.plot_state.series_picker_open,
                        );
                    } else {
                        if show_inline_filter {
                            ui.separator();
                            let fw = ui.available_width().clamp(96.0_f32, 140.0_f32);
                            filter_changed |= ui
                                .add(
                                    egui::TextEdit::singleline(&mut self.filter)
                                        .id(ui.make_persistent_id("data-view-inline-filter"))
                                        .hint_text("Filter…")
                                        .font(FontId::proportional(12.0_f32))
                                        .desired_width(fw),
                                )
                                .changed();
                            if bar_filtered {
                                ui.label(
                                    design::mono_bold(
                                        format!(
                                            "{}/{}",
                                            DisplayCount(bar_count),
                                            DisplayCount(initial_data.len())
                                        ),
                                        11.0_f32,
                                    )
                                    .color(p.accent),
                                );
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("×").size(12.0_f32).color(p.muted),
                                        )
                                        .small()
                                        .frame(false),
                                    )
                                    .on_hover_text("Clear filter")
                                    .clicked()
                                {
                                    self.filter.clear();
                                    filter_changed = true;
                                }
                            }
                        }
                        if self.layout == Layout::Table && bar_pages > 1 {
                            ui.separator();
                            if ui
                                .add_enabled(
                                    self.page > 0,
                                    egui::Button::new(RichText::new("◀").size(11.0_f32)).small(),
                                )
                                .clicked()
                            {
                                self.page = self.page.saturating_sub(1);
                                if self.selected_row.is_none() {
                                    self.record = self.page.saturating_mul(TABLE_PAGE);
                                }
                            }
                            ui.label(
                                design::mono_bold(
                                    format!(
                                        "{}/{}",
                                        DisplayCount(self.page + 1),
                                        DisplayCount(bar_pages)
                                    ),
                                    11.5_f32,
                                )
                                .color(p.text),
                            );
                            if ui
                                .add_enabled(
                                    self.page + 1 < bar_pages,
                                    egui::Button::new(RichText::new("▶").size(11.0_f32)).small(),
                                )
                                .clicked()
                            {
                                self.page = self.page.saturating_add(1);
                                if self.selected_row.is_none() {
                                    self.record = self.page.saturating_mul(TABLE_PAGE);
                                }
                            }
                        } else if self.layout == Layout::Record && bar_count > 0 {
                            let prev_record = self.record;
                            ui.separator();
                            if ui
                                .add_enabled(
                                    self.record > 0,
                                    egui::Button::new(RichText::new("◀").size(11.0_f32)).small(),
                                )
                                .clicked()
                            {
                                self.record = self.record.saturating_sub(1);
                            }
                            let mut position = self.record.saturating_add(1);
                            ui.add(egui::DragValue::new(&mut position).range(1..=bar_count));
                            self.record = position.saturating_sub(1);
                            ui.label(
                                design::mono_bold(
                                    format!("/{}", DisplayCount(bar_count)),
                                    11.5_f32,
                                )
                                .color(p.muted),
                            );
                            if ui
                                .add_enabled(
                                    self.record + 1 < bar_count,
                                    egui::Button::new(RichText::new("▶").size(11.0_f32)).small(),
                                )
                                .clicked()
                            {
                                self.record = self.record.saturating_add(1);
                            }
                            if bar_filtered && self.record != prev_record {
                                self.active_match = self.record;
                            }
                        }
                    }
                });
            }
        });
        let bar_rect = bar_resp.response.rect;
        ui.painter().hline(
            bar_rect.x_range(),
            bar_rect.bottom() - 0.5_f32,
            Stroke::new(1.0_f32, p.hairline),
        );

        let has_header = self.header;
        let header_offset = usize::from(has_header).min(rows.len());
        let data = &rows[header_offset..];
        let rich_data = rich_rows.map(|rr| &rr[header_offset.min(rr.len())..]);
        egui::Frame::new()
            .inner_margin(egui::Margin {
                left: 10,
                right: 10,
                top: 6,
                bottom: 8,
            })
            .show(ui, |ui| {
        if self.layout == Layout::Plot {
            let plot_colors = plot_series_colors(p);
            if columns <= 8 {
                let mut toggle: Option<(usize, bool)> = None;
                egui::Frame::new()
                    .inner_margin(egui::Margin::ZERO)
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 3.0_f32);
                            let mut y_iter = self.y.iter().copied().peekable();
                            let mut rank = 0_usize;
                            for c in 0..columns {
                                while y_iter.peek().is_some_and(|&yc| yc < c) {
                                    y_iter.next();
                                    rank += 1;
                                }
                                let enabled = y_iter.peek() == Some(&c);
                                let full = column_label(rows, has_header, c);
                                let short = truncate_inline_cow(&full, 28);
                                let dot_col = plot_colors[rank % plot_colors.len()];
                                if series_legend_toggle(ui, enabled, dot_col, &short, &full, p) {
                                    toggle = Some((c, enabled));
                                }
                            }
                        });
                    });
                if let Some((c, was_enabled)) = toggle {
                    if was_enabled {
                        self.y.remove(&c);
                    } else {
                        self.y.insert(c);
                    }
                }
            } else if self.plot_state.series_picker_open {
                let mut toggle: Option<(usize, bool)> = None;
                egui::Frame::new()
                    .fill(p.panel)
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .corner_radius(6)
                    .inner_margin(egui::Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width().max(1.0_f32));
                        ui.horizontal_wrapped(|ui| {
                            theme::glyph(ui, theme::Icon::Search, p.muted);
                            let sw = (ui.available_width() - 90.0_f32)
                                .clamp(96.0_f32, 240.0_f32)
                                .min(ui.available_width().max(40.0_f32));
                            ui.add(
                                egui::TextEdit::singleline(&mut self.plot_state.series_filter)
                                    .hint_text("Filter series columns…")
                                    .desired_width(sw),
                            );
                            if !self.plot_state.series_filter.is_empty()
                                && ui.small_button("Clear").clicked()
                            {
                                self.plot_state.series_filter.clear();
                            }
                        });
                        ui.add_space(4.0_f32);
                        let q = self.plot_state.series_filter.trim().to_lowercase();
                        egui::ScrollArea::vertical()
                            .id_salt("plot-series-picker")
                            .max_height(128.0_f32)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 3.0_f32);
                                    let mut shown = 0_usize;
                                    let mut y_iter = self.y.iter().copied().peekable();
                                    let mut rank = 0_usize;
                                    for c in 0..columns {
                                        while y_iter.peek().is_some_and(|&yc| yc < c) {
                                            y_iter.next();
                                            rank += 1;
                                        }
                                        let enabled = y_iter.peek() == Some(&c);
                                        let full = column_label(rows, has_header, c);
                                        if !q.is_empty() && !contains_ignore_case(&full, &q) {
                                            continue;
                                        }
                                        shown += 1;
                                        let short = truncate_inline_cow(&full, 28);
                                        let dot_col = plot_colors[rank % plot_colors.len()];
                                        if series_legend_toggle(ui, enabled, dot_col, &short, &full, p)
                                        {
                                            toggle = Some((c, enabled));
                                        }
                                    }
                                    if shown == 0 {
                                        ui.label(
                                            RichText::new("No columns match series filter.")
                                                .size(theme::SMALL_TEXT)
                                                .color(p.muted),
                                        );
                                    }
                                });
                            });
                    });
                if let Some((c, was_enabled)) = toggle {
                    if was_enabled {
                        self.y.remove(&c);
                    } else {
                        self.y.insert(c);
                    }
                }
            } else if !self.y.is_empty() {
                // Compact color-dot legend chips for active series when picker is collapsed.
                let max_chips = 10_usize;
                let total_active = self.y.len();
                let mut remove_col: Option<usize> = None;
                egui::Frame::new()
                    .inner_margin(egui::Margin::symmetric(8, 0))
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 3.0_f32);
                            for (rank, &c) in self.y.iter().take(max_chips).enumerate() {
                                let full = column_label(rows, has_header, c);
                                let short = truncate_inline_cow(&full, 24);
                                let dot_col = plot_colors[rank % plot_colors.len()];
                                if series_legend_toggle(ui, true, dot_col, &short, &full, p) {
                                    remove_col = Some(c);
                                }
                            }
                            if total_active > max_chips {
                                let extra = total_active.saturating_sub(max_chips);
                                if ui
                                    .small_button(format!("+{extra} more"))
                                    .on_hover_text("Open series picker")
                                    .clicked()
                                {
                                    self.plot_state.series_picker_open = true;
                                }
                            }
                        });
                    });
                if let Some(c) = remove_col {
                    self.y.remove(&c);
                }
            }
            ui.add_space(4.0_f32);
            let selection_matches = self.selection.as_ref().is_some_and(|(mk, h, x, y)| {
                *mk == meta_key && *h == has_header && *x == self.x && *y == self.y
            });
            if !selection_matches {
                self.series = self
                    .y
                    .iter()
                    .map(|&c| {
                        let points: Vec<_> = data
                            .iter()
                            .enumerate()
                            .map(|(i, r)| {
                                let x = match self.x {
                                    Some(x) => r.get(x).and_then(|v| number(v)),
                                    None => Some((i + 1) as f64),
                                }?;
                                let y = r.get(c).and_then(|v| number(v))?;
                                Some([x, y])
                            })
                            .collect();
                        (column_label(rows, has_header, c).into_owned(), points)
                    })
                    .collect();
                self.series_stats = compute_plot_series_stats(&self.series);
                self.series_gen = self.series_gen.wrapping_add(1);
                self.selection = Some((meta_key, has_header, self.x, self.y.clone()));
                self.plot_state.reset_view();
            }
            let x_label_text = self
                .x
                .map(|c| column_label(rows, has_header, c))
                .unwrap_or(Cow::Borrowed("Row number"));
            let avail_h = ui.available_height();
            let height = (avail_h - 8.0_f32).clamp(200.0_f32, 640.0_f32);
            if avail_h >= 210.0_f32 {
                plot(
                    ui,
                    &self.series,
                    &self.series_stats,
                    self.series_gen,
                    x_label_text.as_ref(),
                    height,
                    &mut self.plot_state,
                );
            } else {
                egui::ScrollArea::vertical()
                    .id_salt("plot-viewport")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        plot(
                            ui,
                            &self.series,
                            &self.series_stats,
                            self.series_gen,
                            x_label_text.as_ref(),
                            height,
                            &mut self.plot_state,
                        );
                    });
            }
        } else {
            let filtered = !self.filter.trim().is_empty();
            let indexed = filtered || self.order.column.is_some();
            if filter_changed {
                self.filter_rev = self.filter_rev.wrapping_add(1);
                self.active_match = 0;
                self.scroll_to_active = filtered;
            }
            if filter_changed || reordered || self.filter_header != Some(has_header) {
                self.sync_index(data, has_header, header_offset);
                if filter_changed || reordered {
                    ui.ctx().request_repaint();
                }
            }
            let count = if indexed { self.matches.len() } else { data.len() };
            if count == 0 {
                self.scroll_to_active = false;
                ui.add_space(6.0_f32);
                let empty_card = egui::Frame::new()
                    .fill(p.panel)
                    .stroke(Stroke::new(1.0_f32, p.border))
                    .corner_radius(6)
                    .inner_margin(egui::Margin::symmetric(18, 20))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width().max(1.0_f32));
                        ui.vertical_centered(|ui| {
                            if filtered {
                                theme::glyph(ui, theme::Icon::Search, p.muted);
                                ui.add_space(4.0_f32);
                            }
                            ui.label(
                                design::semibold(
                                    if filtered {
                                        "No rows match the current filter"
                                    } else {
                                        "No data rows"
                                    },
                                    theme::BODY_TEXT,
                                )
                                .color(p.text),
                            );
                            ui.add_space(2.0_f32);
                            let sub = if filtered {
                                format!(
                                    "No rows in {} contain \"{}\".",
                                    DisplayCounted(data.len(), "row", "rows"),
                                    truncate_inline_cow(self.filter.trim(), 48)
                                )
                            } else if rows.len() == 1 && has_header {
                                format!(
                                    "{} defined in the header row, with 0 data rows below it.",
                                    DisplayCounted(columns, "column", "columns")
                                )
                            } else if columns > 0 {
                                format!(
                                    "This table defines {} and currently contains 0 rows.",
                                    DisplayCounted(columns, "column", "columns")
                                )
                            } else {
                                "This dataset is empty.".to_owned()
                            };
                            ui.add(
                                egui::Label::new(
                                    RichText::new(sub)
                                        .size(theme::SMALL_TEXT)
                                        .color(p.muted),
                                )
                                .wrap(),
                            );
                            if !filtered && columns > 0 {
                                ui.add_space(10.0_f32);
                                let schema_max_w = ui.available_width().min(720.0_f32).max(120.0_f32);
                                ui.allocate_ui_with_layout(
                                    egui::vec2(schema_max_w, 0.0_f32),
                                    egui::Layout::top_down(Align::Min),
                                    |ui| {
                                        ui.set_max_width(schema_max_w);
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing =
                                                egui::vec2(6.0_f32, 6.0_f32);
                                            let max_chips = 48_usize;
                                            let name_font =
                                                FontId::new(11.5_f32, theme::font_mono_bold());
                                            let sep_font = FontId::monospace(11.5_f32);
                                            let type_font = FontId::monospace(11.0_f32);
                                            let sep_col = p.muted.gamma_multiply(0.75_f32);
                                            for c in 0..columns.min(max_chips) {
                                                let col_name = column_label(rows, has_header, c);
                                                let short_name =
                                                    truncate_inline_cow(&col_name, 28);
                                                let inferred_type: &str = self
                                                    .declared_types
                                                    .get(c)
                                                    .map(String::as_str)
                                                    .filter(|s| !s.is_empty())
                                                    .unwrap_or_else(|| {
                                                        infer_empty_col_type(col_name.as_ref())
                                                    });
                                                let tone = schema_type_tone(inferred_type, p);
                                                let mut job = egui::text::LayoutJob::default();
                                                job.append(
                                                    short_name.as_ref(),
                                                    0.0_f32,
                                                    egui::TextFormat::simple(
                                                        name_font.clone(),
                                                        p.ink_on(p.text, p.plinth),
                                                    ),
                                                );
                                                job.append(
                                                    " : ",
                                                    0.0_f32,
                                                    egui::TextFormat::simple(
                                                        sep_font.clone(),
                                                        sep_col,
                                                    ),
                                                );
                                                job.append(
                                                    inferred_type,
                                                    0.0_f32,
                                                    egui::TextFormat::simple(
                                                        type_font.clone(),
                                                        p.ink_on(tone, p.plinth),
                                                    ),
                                                );
                                                let chip = egui::Frame::new()
                                                    .fill(p.plinth)
                                                    .stroke(Stroke::new(0.75_f32, p.hairline))
                                                    .corner_radius(4)
                                                    .inner_margin(egui::Margin::symmetric(7, 3))
                                                    .show(ui, |ui| {
                                                        ui.add(
                                                            egui::Label::new(job)
                                                                .wrap_mode(
                                                                    egui::TextWrapMode::Extend,
                                                                )
                                                                .selectable(false),
                                                        );
                                                    });
                                                if short_name.as_ref() != col_name.as_ref() {
                                                    on_hover_text_lazy(chip.response, || {
                                                        format!("{col_name} : {inferred_type}")
                                                    });
                                                }
                                            }
                                            if columns > max_chips {
                                                let extra = columns - max_chips;
                                                let mut extra_buf = StackStr::<32>::new();
                                                let _ = write!(extra_buf, "+{extra} more");
                                                telemetry_pill(ui, extra_buf.as_str(), p.muted, p);
                                            }
                                        });
                                    },
                                );
                            }
                            if filtered && show_inline_filter {
                                ui.add_space(8.0_f32);
                                if ui.button("Clear filter").clicked() {
                                    self.filter.clear();
                                    self.filter_rev = self.filter_rev.wrapping_add(1);
                                    self.filter_header = None;
                                    self.active_match = 0;
                                    self.scroll_to_active = false;
                                    ui.ctx().request_repaint();
                                }
                            } else if !filtered && rows.len() == 1 && has_header && show_header_toggle {
                                ui.add_space(8.0_f32);
                                if ui.button("Treat first row as data").clicked() {
                                    self.header = false;
                                    self.filter_header = None;
                                    ui.ctx().request_repaint();
                                }
                            }
                        });
                    });
                design::specimen_card_chrome(
                    ui.painter(),
                    empty_card.response.rect,
                    6.0_f32,
                    None,
                    p,
                    dark,
                );
                return;
            }
            if self.layout == Layout::Record {
                if self.scroll_to_active && filtered && count > 0 {
                    self.record = self.active_match.min(count.saturating_sub(1));
                    self.scroll_to_active = false;
                }
                self.record = self.record.min(count.saturating_sub(1));
                let mut back_to_table = false;
                if !ui.ctx().wants_keyboard_input() {
                    let (esc, up, down) = ui.input_mut(|i| {
                        (
                            i.consume_key(egui::Modifiers::NONE, egui::Key::Escape),
                            i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                            i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
                        )
                    });
                    if esc {
                        back_to_table = true;
                    } else if up && self.record > 0 {
                        self.record = self.record.saturating_sub(1);
                        if filtered {
                            self.active_match = self.record;
                        }
                    } else if down && self.record + 1 < count {
                        self.record = self.record.saturating_add(1);
                        if filtered {
                            self.active_match = self.record;
                        }
                    }
                }
                self.page = self.record / TABLE_PAGE;
                let index = if indexed { self.matches[self.record] } else { self.record };
                self.selected_row = Some(header_offset + index);
                if back_to_table {
                    self.layout = Layout::Table;
                    self.scroll_to_selected = true;
                    ui.ctx().request_repaint();
                    return;
                }
                let focus_col = self.selected_col.or(self.order.column);
                let rich_row = rich_data.and_then(|rd| rd.get(index)).map(Vec::as_slice);
                let needle_lower = self.filter.trim().to_lowercase();
                let clear_focus = record_sheet(
                    ui,
                    index,
                    &data[index],
                    rich_row,
                    columns,
                    rows,
                    has_header,
                    focus_col,
                    self.selected_col.is_some(),
                    &mut self.expanded_blob,
                    &mut self.blob_hex_cache,
                    header_offset + index,
                    &needle_lower,
                );
                if clear_focus {
                    self.selected_col = None;
                }
                return;
            }
            let pages = count.div_ceil(TABLE_PAGE).max(1);
            self.page = self.page.min(pages.saturating_sub(1));
            let initial_page_start = self.page.saturating_mul(TABLE_PAGE);
            // Keyboard navigation (Up / Down / Enter / Esc) when no text input is focused.
            if !ui.ctx().wants_keyboard_input() {
                let current_sel_pos = self
                    .selected_row
                    .and_then(|raw| raw.checked_sub(header_offset))
                    .and_then(|data_idx| self.result_position(data_idx, indexed, data.len()));
                let nav = ui.input_mut(|i| {
                    let down = i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown);
                    let up = i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp);
                    let enter = current_sel_pos.is_some()
                        && i.consume_key(egui::Modifiers::NONE, egui::Key::Enter);
                    let esc = (self.selected_row.is_some() || self.expanded_blob.is_some())
                        && i.consume_key(egui::Modifiers::NONE, egui::Key::Escape);
                    (down, up, enter, esc)
                });
                if nav.0 {
                    let next_pos = current_sel_pos
                        .map(|pos| pos.saturating_add(1).min(count.saturating_sub(1)))
                        .unwrap_or_else(|| initial_page_start.min(count.saturating_sub(1)));
                    let data_idx = if indexed { self.matches[next_pos] } else { next_pos };
                    self.selected_row = Some(header_offset + data_idx);
                    self.record = next_pos;
                    self.page = next_pos / TABLE_PAGE;
                    if filtered {
                        self.active_match = next_pos;
                    }
                    self.scroll_to_selected = true;
                } else if nav.1 {
                    let prev_pos = current_sel_pos
                        .map(|pos| pos.saturating_sub(1))
                        .unwrap_or_else(|| initial_page_start.min(count.saturating_sub(1)));
                    let data_idx = if indexed { self.matches[prev_pos] } else { prev_pos };
                    self.selected_row = Some(header_offset + data_idx);
                    self.record = prev_pos;
                    self.page = prev_pos / TABLE_PAGE;
                    if filtered {
                        self.active_match = prev_pos;
                    }
                    self.scroll_to_selected = true;
                } else if nav.2 {
                    if let Some(pos) = current_sel_pos {
                        self.record = pos;
                        self.page = pos / TABLE_PAGE;
                        self.layout = Layout::Record;
                        ui.ctx().request_repaint();
                        return;
                    }
                } else if nav.3 {
                    if self.expanded_blob.is_some() {
                        self.expanded_blob = None;
                    } else {
                        self.selected_row = None;
                        self.selected_col = None;
                    }
                }
            }
            let active_match_pos = if filtered && count > 0 {
                Some(self.active_match.min(count.saturating_sub(1)))
            } else {
                None
            };
            if self.scroll_to_active {
                if let Some(pos) = active_match_pos {
                    self.page = pos / TABLE_PAGE;
                }
            }
            self.page = self.page.min(pages.saturating_sub(1));
            let page_start = self.page.saturating_mul(TABLE_PAGE);
            let page_end = self
                .page
                .saturating_add(1)
                .saturating_mul(TABLE_PAGE)
                .min(count);
            let page_len = page_end.saturating_sub(page_start);
            let sorted_col = self.order.column.filter(|&c| c < columns);

            // Cache column classification, labels, and measured base widths per dataset/page/font-size.
            let font_scale_bits = ui.ctx().zoom_factor().to_bits()
                ^ ui.ctx().pixels_per_point().to_bits().rotate_left(7);
            let text_size_bits = theme::SMALL_TEXT.to_bits()
                ^ ui.style()
                    .text_styles
                    .get(&egui::TextStyle::Body)
                    .map_or(0, |f| f.size.to_bits())
                    .rotate_left(13);
            let cache_key = ColCacheKey {
                rows_ptr: rows.as_ptr() as usize,
                rows_len: rows.len(),
                columns,
                sample_hash,
                has_header,
                page: self.page,
                indexed,
                matches_len: self.matches.len(),
                matches_hash: if indexed {
                    matches_sample_hash(&self.matches, page_start, page_end)
                } else {
                    0
                },
                font_scale_bits,
                text_size_bits,
            };
            let mut kinds_changed = false;
            if self.col_cache.key.as_ref() != Some(&cache_key) {
                let prev_kinds = self.col_cache.kinds.clone();
                let header_font = FontId::new(theme::SMALL_TEXT, theme::font_semibold());
                let mono_font = FontId::monospace(12.5_f32);
                let text_font = FontId::proportional(theme::SMALL_TEXT);
                self.col_cache.kinds.clear();
                self.col_cache.labels.clear();
                self.col_cache.base_widths.clear();
                self.col_cache.kinds.reserve(columns);
                self.col_cache.labels.reserve(columns);
                self.col_cache.base_widths.reserve(columns);
                for c in 0..columns {
                    let kind = classify_column(
                        data,
                        rich_data,
                        indexed,
                        &self.matches,
                        page_start,
                        page_end,
                        c,
                    );
                    let col_label = column_label(rows, has_header, c).into_owned();
                    let short_hdr = truncate_inline_cow(&col_label, 32).into_owned();
                    let hdr_w = ui
                        .painter()
                        .layout_no_wrap(short_hdr, header_font.clone(), p.text)
                        .size()
                        .x
                        + 28.0_f32;
                    let mut longest_sample: &str = "";
                    let mut longest_chars = 0_usize;
                    for pos in page_start..page_end.min(page_start + 48) {
                        let row_i = if indexed { self.matches[pos] } else { pos };
                        let raw = data[row_i].get(c).map(String::as_str).unwrap_or("").trim();
                        let chars = raw.chars().count();
                        if chars > longest_chars {
                            longest_chars = chars;
                            longest_sample = raw;
                        }
                    }
                    let sample_text = if longest_chars > 42 || longest_sample.contains(['\n', '\r']) {
                        cell_excerpt(longest_sample, 42)
                    } else {
                        longest_sample.to_owned()
                    };
                    let sample_font = match kind {
                        ColKind::Numeric | ColKind::Designator | ColKind::CodeToken => {
                            mono_font.clone()
                        }
                        ColKind::Text => text_font.clone(),
                    };
                    let pill_pad = match kind {
                        ColKind::Designator => 36.0_f32,
                        ColKind::CodeToken => 28.0_f32,
                        ColKind::Numeric => 20.0_f32,
                        ColKind::Text => 18.0_f32,
                    };
                    let sample_w = if sample_text.is_empty() {
                        0.0_f32
                    } else {
                        ui.painter()
                            .layout_no_wrap(sample_text, sample_font, p.text)
                            .size()
                            .x
                            + pill_pad
                    };
                    let (min_w, max_w) = match kind {
                        ColKind::Numeric => (76.0_f32, 168.0_f32),
                        ColKind::Designator => (92.0_f32, 232.0_f32),
                        ColKind::CodeToken => (96.0_f32, 238.0_f32),
                        ColKind::Text => (108.0_f32, 286.0_f32),
                    };
                    self.col_cache.kinds.push(kind);
                    self.col_cache.labels.push(col_label);
                    self.col_cache
                        .base_widths
                        .push(hdr_w.max(sample_w).clamp(min_w, max_w));
                }
                kinds_changed = prev_kinds != self.col_cache.kinds;
                self.col_cache.key = Some(cache_key);
                self.col_cache.layout_key = None;
            }
            self.cell_galley_cache.sync_context(
                (
                    meta_key,
                    has_header,
                    font_scale_bits,
                    text_size_bits,
                    theme::galley_epoch(ui.ctx()),
                ),
                kinds_changed,
            );
            let gutter_w = ((formatted_count_len(data.len()) as f32) * 8.0_f32 + 22.0_f32)
                .clamp(44.0_f32, 72.0_f32);
            let avail_w = (ui.available_width() - 2.0_f32).max(160.0_f32);
            let order_layout_key = ColOrderLayoutKey {
                sorted_col,
                avail_w_bits: avail_w.to_bits(),
                gutter_w_bits: gutter_w.to_bits(),
            };
            if self.col_cache.layout_key != Some(order_layout_key) {
                self.col_cache.fields.clear();
                self.col_cache.fields.reserve(columns);
                if let Some(sc) = sorted_col {
                    self.col_cache.fields.push(sc);
                }
                for c in 0..columns {
                    if Some(c) != sorted_col {
                        self.col_cache.fields.push(c);
                    }
                }
                self.col_cache.widths.clear();
                self.col_cache.widths.reserve(self.col_cache.fields.len());
                let mut text_count = 0_usize;
                let mut sum_w = 0.0_f32;
                for &c in &self.col_cache.fields {
                    let w = self
                        .col_cache
                        .base_widths
                        .get(c)
                        .copied()
                        .unwrap_or(112.0_f32);
                    if self.col_cache.kinds.get(c).copied().unwrap_or(ColKind::Text)
                        == ColKind::Text
                    {
                        text_count += 1;
                    }
                    sum_w += w;
                    self.col_cache.widths.push(w);
                }
                let raw_total_w = gutter_w + sum_w;
                if raw_total_w < avail_w && !self.col_cache.widths.is_empty() {
                    let extra = avail_w - raw_total_w;
                    if text_count > 0 {
                        let per = extra / text_count as f32;
                        for (w, &c) in self
                            .col_cache
                            .widths
                            .iter_mut()
                            .zip(&self.col_cache.fields)
                        {
                            if self.col_cache.kinds.get(c).copied().unwrap_or(ColKind::Text)
                                == ColKind::Text
                            {
                                *w += per;
                            }
                        }
                    } else {
                        let per = extra / self.col_cache.widths.len() as f32;
                        for w in &mut self.col_cache.widths {
                            *w += per;
                        }
                    }
                    sum_w += extra;
                }
                self.col_cache.row_w = (gutter_w + sum_w).max(avail_w);
                self.col_cache.layout_key = Some(order_layout_key);
            }
            let fields = &self.col_cache.fields;
            let col_widths = &self.col_cache.widths;
            let col_kinds = &self.col_cache.kinds;
            let col_labels = &self.col_cache.labels;
            let row_w = self.col_cache.row_w;
            let matches = &self.matches;
            let order = &self.order;
            let filter_rev = self.filter_rev;
            let needs_hscroll = row_w > avail_w + 1.0_f32;
            let header_h = 30.0_f32;
            let row_h = 26.0_f32;
            let content_h = (page_len as f32) * row_h;
            let hscroll_reserve = if needs_hscroll { 14.0_f32 } else { 0.0_f32 };
            let footer_h = 24.0_f32;
            let blob_reserve = if self.expanded_blob.is_some() {
                196.0_f32
            } else {
                0.0_f32
            };
            let safe = crate::desktop::renderers::shell::hud_safe_zones(ui.ctx());
            let hud_bottom_reserve = safe.bottom_right_height;
            let max_body_h = (ui.available_height()
                - header_h
                - hscroll_reserve
                - footer_h
                - blob_reserve
                - hud_bottom_reserve
                - 6.0_f32)
                .max(96.0_f32);
            let body_h = content_h.min(max_body_h).max(row_h);
            let blob_fill = p.blue.gamma_multiply(if dark { 0.16_f32 } else { 0.10_f32 });
            let blob_stroke = p.blue.gamma_multiply(if dark { 0.42_f32 } else { 0.34_f32 });
            let blob_active_fill = p.accent.gamma_multiply(if dark { 0.22_f32 } else { 0.16_f32 });
            let blob_active_stroke = p.accent.gamma_multiply(0.62_f32);
            let blob_fg = p.ink_on(p.blue, blob_fill);
            let blob_active_fg = p.ink(p.accent);
            let filter_needle = self.filter.trim().to_lowercase();
            let filter_hl_bg = p.amber.gamma_multiply(if dark { 0.36_f32 } else { 0.30_f32 });
            let active_filter_hl_bg =
                p.accent.gamma_multiply(if dark { 0.44_f32 } else { 0.32_f32 });
            let expanded_blob_now = self.expanded_blob;
            let mut blob_toggle: Option<(usize, usize)> = None;
            let zebra_fill = if dark {
                p.panel.lerp_to_gamma(p.field, 0.52_f32)
            } else {
                p.panel.lerp_to_gamma(p.header, 0.36_f32)
            };
            let hover_fill = p.hover.gamma_multiply(if dark { 0.55_f32 } else { 0.50_f32 });
            let selected_fill = p.panel.lerp_to_gamma(p.selection, 0.52_f32);
            let selected_hover_fill = p.panel.lerp_to_gamma(p.selection, 0.72_f32);
            let active_match_fill =
                p.panel.lerp_to_gamma(p.accent, if dark { 0.16_f32 } else { 0.12_f32 });
            let active_match_hover_fill =
                p.panel.lerp_to_gamma(p.accent, if dark { 0.22_f32 } else { 0.18_f32 });
            let cell_active_match_fill =
                p.accent.gamma_multiply(if dark { 0.12_f32 } else { 0.10_f32 });
            let cell_active_match_stroke = Stroke::new(1.0_f32, p.accent.gamma_multiply(0.55_f32));
            let cell_hover_stroke = Stroke::new(1.0_f32, p.accent.gamma_multiply(0.35_f32));
            let cell_selected_stroke = Stroke::new(1.0_f32, p.accent.gamma_multiply(0.68_f32));
            let desig_fill = p.accent.gamma_multiply(if dark { 0.14_f32 } else { 0.11_f32 });
            let desig_stroke = p.accent.gamma_multiply(if dark { 0.38_f32 } else { 0.34_f32 });
            let desig_fg = p.ink(p.accent);
            let neg_fg = p.ink(theme::ACCENT);
            let token_fill = p.plinth;
            let token_stroke = p.hairline;
            let null_fill = p.plinth.gamma_multiply(0.92_f32);
            let null_stroke = Stroke::new(0.75_f32, p.hairline.gamma_multiply(0.9_f32));
            let hdr_div_stroke = Stroke::new(0.75_f32, p.hairline);
            let hdr_active_stroke = Stroke::new(2.0_f32, p.accent);
            let row_bottom_stroke = Stroke::new(0.5_f32, p.hairline.gamma_multiply(0.70_f32));
            let gutter_div_stroke = Stroke::new(0.5_f32, p.hairline.gamma_multiply(0.65_f32));
            let col_div_stroke = Stroke::new(0.5_f32, p.hairline.gamma_multiply(0.55_f32));
            let header_font = FontId::new(theme::SMALL_TEXT, theme::font_semibold());
            let header_sort_font = FontId::new(theme::SMALL_TEXT, theme::font_mono_bold());
            let gutter_font = FontId::monospace(12.0_f32);
            let gutter_bold_font = FontId::new(12.0_f32, theme::font_mono_bold());
            let num_font = FontId::monospace(12.5_f32);
            let cell_text_font = FontId::proportional(theme::SMALL_TEXT);
            let pill_font = FontId::monospace(11.5_f32);
            let pill_bold_font = FontId::new(11.5_f32, theme::font_mono_bold());
            let null_font = FontId::new(11.0_f32, theme::font_italic());
            let selected_data_row = self
                .selected_row
                .and_then(|raw| raw.checked_sub(header_offset))
                .filter(|&i| i < data.len());
            let selected_col = self.selected_col;
            let scroll_offset_y = if self.scroll_to_active {
                self.scroll_to_active = false;
                self.scroll_to_selected = false;
                active_match_pos
                    .filter(|&pos| pos >= page_start && pos < page_end)
                    .map(|pos| {
                        let offset_in_page = pos - page_start;
                        let max_scroll = (content_h - body_h).max(0.0_f32);
                        ((offset_in_page as f32) * row_h - (body_h - row_h) * 0.5_f32)
                            .clamp(0.0_f32, max_scroll)
                    })
            } else if self.scroll_to_selected {
                self.scroll_to_selected = false;
                selected_data_row
                    .and_then(|data_idx| self.result_position(data_idx, indexed, data.len()))
                    .filter(|&pos| pos >= page_start && pos < page_end)
                    .map(|sel_pos| {
                        let offset_in_page = sel_pos - page_start;
                        let max_scroll = (content_h - body_h).max(0.0_f32);
                        ((offset_in_page as f32) * row_h - (body_h - row_h) * 0.5_f32)
                            .clamp(0.0_f32, max_scroll)
                    })
            } else {
                None
            };
            let cell_cache = &mut self.cell_galley_cache;
            let mut open_record: Option<(usize, usize, Option<usize>)> = None;
            let mut select_change: Option<Option<(usize, Option<usize>)>> = None;
            let mut sort_toggle: Option<(usize, bool)> = None;

            #[derive(Clone, Copy)]
            enum CellTooltipKind {
                SqlNull,
                SqlBlob { total_bytes: usize, is_open: bool },
                Empty,
                Numeric,
                Designator,
                CodeToken,
                Text { long_or_multi: bool },
            }

            let table_resp = egui::Frame::new()
                .fill(p.panel)
                .stroke(Stroke::new(1.0_f32, p.border))
                .corner_radius(6)
                .inner_margin(1)
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing = egui::Vec2::ZERO;

                    let card_inner_left = ui.max_rect().left();
                    let card_inner_right = ui.max_rect().right();
                    let prev_clip_margin = ui.visuals().clip_rect_margin;
                    ui.visuals_mut().clip_rect_margin = 0.0_f32;
                    let prev_scroll = ui.spacing().scroll;
                    let prev_inactive_fg = ui.visuals().widgets.inactive.fg_stroke.color;
                    let prev_hovered_fg = ui.visuals().widgets.hovered.fg_stroke.color;
                    if needs_hscroll {
                        let sc = &mut ui.spacing_mut().scroll;
                        sc.floating = false;
                        sc.bar_width = 7.0_f32;
                        sc.bar_inner_margin = 3.0_f32;
                        sc.bar_outer_margin = 3.0_f32;
                        ui.visuals_mut().widgets.inactive.fg_stroke.color =
                            p.muted.gamma_multiply(if dark { 0.55_f32 } else { 0.50_f32 });
                        ui.visuals_mut().widgets.hovered.fg_stroke.color =
                            p.muted.gamma_multiply(if dark { 0.85_f32 } else { 0.80_f32 });
                    }

                    let hscroll_out = egui::ScrollArea::horizontal()
                        .id_salt("data-table-hscroll")
                        .scroll_bar_visibility(if needs_hscroll {
                            egui::scroll_area::ScrollBarVisibility::AlwaysVisible
                        } else {
                            egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded
                        })
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            if needs_hscroll {
                                ui.spacing_mut().scroll = prev_scroll;
                                ui.visuals_mut().widgets.inactive.fg_stroke.color =
                                    prev_inactive_fg;
                                ui.visuals_mut().widgets.hovered.fg_stroke.color = prev_hovered_fg;
                            }
                            ui.set_min_width(row_w);
                            ui.spacing_mut().item_spacing = egui::Vec2::ZERO;

                            let hclip = ui.clip_rect().intersect(egui::Rect::from_min_max(
                                egui::pos2(card_inner_left, ui.clip_rect().top()),
                                egui::pos2(card_inner_right, ui.clip_rect().bottom()),
                            ));
                            ui.set_clip_rect(hclip);
                            let vis_left = hclip.left() - 1.0_f32;
                            let vis_right = hclip.right() + 1.0_f32;

                            // Crisp sticky header row pinned above vertical scroll body.
                            let (hdr_rect, _) = ui.allocate_exact_size(
                                egui::vec2(row_w, header_h),
                                egui::Sense::hover(),
                            );
                            ui.painter().rect_filled(
                                hdr_rect,
                                CornerRadius {
                                    nw: 5,
                                    ne: 5,
                                    sw: 0,
                                    se: 0,
                                },
                                p.header,
                            );
                            let mut x = hdr_rect.left();
                            let num_hdr_rect = egui::Rect::from_min_size(
                                egui::pos2(x, hdr_rect.top()),
                                egui::vec2(gutter_w, header_h),
                            );
                            if num_hdr_rect.right() >= vis_left && num_hdr_rect.left() <= vis_right
                            {
                                let num_hdr_resp = ui.interact(
                                    num_hdr_rect,
                                    ui.id().with("tbl-hdr-idx"),
                                    egui::Sense::hover(),
                                );
                                ui.painter().text(
                                    egui::pos2(
                                        num_hdr_rect.right() - 10.0_f32,
                                        num_hdr_rect.center().y,
                                    ),
                                    egui::Align2::RIGHT_CENTER,
                                    "#",
                                    gutter_bold_font.clone(),
                                    p.muted,
                                );
                                num_hdr_resp.on_hover_text(
                                    "Original data row number, not its rank. Click to select row; double-click or press Enter to inspect its full record.",
                                );
                                ui.painter().line_segment(
                                    [
                                        egui::pos2(num_hdr_rect.right(), hdr_rect.top() + 5.0_f32),
                                        egui::pos2(
                                            num_hdr_rect.right(),
                                            hdr_rect.bottom() - 5.0_f32,
                                        ),
                                    ],
                                    hdr_div_stroke,
                                );
                            }
                            x += gutter_w;

                            for (idx, &c) in fields.iter().enumerate() {
                                let w = col_widths[idx];
                                if x + w < vis_left || x > vis_right {
                                    x += w;
                                    continue;
                                }
                                let kind = col_kinds.get(c).copied().unwrap_or(ColKind::Text);
                                let col_label =
                                    col_labels.get(c).map(String::as_str).unwrap_or("");
                                let cell_rect = egui::Rect::from_min_size(
                                    egui::pos2(x, hdr_rect.top()),
                                    egui::vec2(w, header_h),
                                );
                                let resp = ui
                                    .interact(
                                        cell_rect,
                                        ui.id().with(("tbl-hdr", c)),
                                        egui::Sense::click(),
                                    )
                                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                                if resp.hovered() {
                                    let hdr_cr = CornerRadius {
                                        nw: 0,
                                        ne: if idx + 1 == fields.len() { 5 } else { 0 },
                                        sw: 0,
                                        se: 0,
                                    };
                                    ui.painter().rect_filled(cell_rect, hdr_cr, p.hover);
                                }
                                let active = Some(c) == sorted_col;
                                let sort_arrow = order.indicator(c);
                                let title_color = if active {
                                    p.ink_on(p.accent, p.header)
                                } else {
                                    p.text
                                };
                                let inner_w = (w - 18.0_f32).max(16.0_f32);
                                let mut job = egui::text::LayoutJob::default();
                                let tf = egui::TextFormat {
                                    font_id: header_font.clone(),
                                    color: title_color,
                                    ..Default::default()
                                };
                                if let Some(arrow) = sort_arrow {
                                    job.append(col_label, 0.0_f32, tf.clone());
                                    job.append(" ", 0.0_f32, tf);
                                    job.append(
                                        arrow,
                                        0.0_f32,
                                        egui::TextFormat {
                                            font_id: header_sort_font.clone(),
                                            color: title_color,
                                            ..Default::default()
                                        },
                                    );
                                } else {
                                    job.append(col_label, 0.0_f32, tf);
                                }
                                job.wrap.max_width = inner_w;
                                job.wrap.max_rows = 1;
                                let galley = ui.painter().layout_job(job);
                                let text_x = if kind == ColKind::Numeric {
                                    (cell_rect.right() - 10.0_f32 - galley.size().x)
                                        .max(cell_rect.left() + 8.0_f32)
                                } else {
                                    cell_rect.left() + 9.0_f32
                                };
                                ui.painter().galley(
                                    egui::pos2(
                                        text_x,
                                        cell_rect.center().y - galley.size().y * 0.5_f32,
                                    ),
                                    galley,
                                    title_color,
                                );
                                if active {
                                    ui.painter().line_segment(
                                        [
                                            egui::pos2(
                                                cell_rect.left() + 4.0_f32,
                                                cell_rect.bottom() - 1.5_f32,
                                            ),
                                            egui::pos2(
                                                cell_rect.right() - 4.0_f32,
                                                cell_rect.bottom() - 1.5_f32,
                                            ),
                                        ],
                                        hdr_active_stroke,
                                    );
                                }
                                if idx + 1 < fields.len() {
                                    ui.painter().line_segment(
                                        [
                                            egui::pos2(cell_rect.right(), hdr_rect.top() + 5.0_f32),
                                            egui::pos2(
                                                cell_rect.right(),
                                                hdr_rect.bottom() - 5.0_f32,
                                            ),
                                        ],
                                        hdr_div_stroke,
                                    );
                                }
                                if resp.clicked() {
                                    sort_toggle = Some((c, kind == ColKind::Numeric));
                                }
                                on_hover_text_lazy(resp, || {
                                    format!("{col_label}\nClick to sort column")
                                });
                                x += w;
                            }
                            ui.painter().line_segment(
                                [
                                    egui::pos2(hdr_rect.left(), hdr_rect.bottom() - 0.5_f32),
                                    egui::pos2(hdr_rect.right(), hdr_rect.bottom() - 0.5_f32),
                                ],
                                Stroke::new(1.0_f32, p.border),
                            );

                            // Virtualized vertically scrollable engineering table body.
                            let mut vscroll = egui::ScrollArea::vertical()
                                .id_salt("data-table-vscroll")
                                .max_height(body_h)
                                .auto_shrink([false, true]);
                            if let Some(target_y) = scroll_offset_y {
                                vscroll = vscroll.vertical_scroll_offset(target_y);
                            }
                            vscroll.show_rows(ui, row_h, page_len, |ui, row_range| {
                                ui.set_min_width(row_w);
                                ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
                                let body_clip = ui.clip_rect().intersect(egui::Rect::from_min_max(
                                    egui::pos2(card_inner_left, ui.clip_rect().top()),
                                    egui::pos2(card_inner_right, ui.clip_rect().bottom()),
                                ));
                                ui.set_clip_rect(body_clip);
                                let row_vis_left = body_clip.left() - 1.0_f32;
                                let row_vis_right = body_clip.right() + 1.0_f32;
                                let mut dash_galley: Option<Arc<egui::Galley>> = None;
                                let mut null_galley: Option<Arc<egui::Galley>> = None;
                                let mut count_buf = [0_u8; 26];
                                let mut pill_buf = StackStr::<40>::new();

                                for offset in row_range {
                                    let position = page_start + offset;
                                    let row_i = if indexed {
                                        matches[position]
                                    } else {
                                        position
                                    };
                                    let row = &data[row_i];
                                    let is_selected_row = selected_data_row == Some(row_i);
                                    let is_active_match_row = active_match_pos == Some(position);
                                    let row_hl_bg = if is_active_match_row {
                                        active_filter_hl_bg
                                    } else {
                                        filter_hl_bg
                                    };
                                    let (row_rect, _) = ui.allocate_exact_size(
                                        egui::vec2(row_w, row_h),
                                        egui::Sense::hover(),
                                    );
                                    let hovered = ui.rect_contains_pointer(row_rect);
                                    let row_cr = CornerRadius::ZERO;
                                    if is_active_match_row {
                                        ui.painter().rect_filled(
                                            row_rect,
                                            row_cr,
                                            if hovered {
                                                active_match_hover_fill
                                            } else {
                                                active_match_fill
                                            },
                                        );
                                        ui.painter().rect_filled(
                                            egui::Rect::from_min_size(
                                                row_rect.left_top(),
                                                egui::vec2(2.5_f32, row_h),
                                            ),
                                            CornerRadius::ZERO,
                                            p.accent,
                                        );
                                    } else if is_selected_row {
                                        ui.painter().rect_filled(
                                            row_rect,
                                            row_cr,
                                            if hovered {
                                                selected_hover_fill
                                            } else {
                                                selected_fill
                                            },
                                        );
                                        ui.painter().rect_filled(
                                            egui::Rect::from_min_size(
                                                row_rect.left_top(),
                                                egui::vec2(2.5_f32, row_h),
                                            ),
                                            CornerRadius::ZERO,
                                            p.accent,
                                        );
                                    } else if hovered {
                                        ui.painter().rect_filled(row_rect, row_cr, hover_fill);
                                    } else if offset % 2 == 1 {
                                        ui.painter().rect_filled(row_rect, row_cr, zebra_fill);
                                    }
                                    ui.painter().line_segment(
                                        [
                                            egui::pos2(
                                                row_rect.left(),
                                                row_rect.bottom() - 0.5_f32,
                                            ),
                                            egui::pos2(
                                                row_rect.right(),
                                                row_rect.bottom() - 0.5_f32,
                                            ),
                                        ],
                                        row_bottom_stroke,
                                    );

                                    // Index gutter cell (#)
                                    let mut cx = row_rect.left();
                                    let idx_rect = egui::Rect::from_min_size(
                                        egui::pos2(cx, row_rect.top()),
                                        egui::vec2(gutter_w, row_h),
                                    );
                                    if idx_rect.right() >= row_vis_left
                                        && idx_rect.left() <= row_vis_right
                                    {
                                        let idx_resp = ui
                                            .interact(
                                                idx_rect,
                                                ui.id().with(("tbl-row-idx", row_i)),
                                                egui::Sense::click(),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                                            .on_hover_text(
                                                "Click to select row · Double-click or Enter to inspect full record",
                                            );
                                        let row_num = format_count_buf(row_i + 1, &mut count_buf);
                                        ui.painter().text(
                                            egui::pos2(
                                                idx_rect.right() - 10.0_f32,
                                                idx_rect.center().y,
                                            ),
                                            egui::Align2::RIGHT_CENTER,
                                            row_num,
                                            if is_selected_row || is_active_match_row {
                                                gutter_bold_font.clone()
                                            } else {
                                                gutter_font.clone()
                                            },
                                            if idx_resp.hovered()
                                                || is_selected_row
                                                || is_active_match_row
                                            {
                                                desig_fg
                                            } else {
                                                p.muted
                                            },
                                        );
                                        if idx_resp.double_clicked() {
                                            open_record = Some((position, row_i, None));
                                        } else if idx_resp.clicked() {
                                            select_change =
                                                Some(Some((header_offset + row_i, None)));
                                        }
                                        ui.painter().line_segment(
                                            [
                                                egui::pos2(idx_rect.right(), row_rect.top()),
                                                egui::pos2(idx_rect.right(), row_rect.bottom()),
                                            ],
                                            gutter_div_stroke,
                                        );
                                    }
                                    cx += gutter_w;

                                    let rich_row_slice =
                                        rich_data.and_then(|rd| rd.get(row_i));
                                    let center_y = row_rect.center().y;

                                    for (col_pos, &c) in fields.iter().enumerate() {
                                        let w = col_widths[col_pos];
                                        if cx + w < row_vis_left || cx > row_vis_right {
                                            cx += w;
                                            continue;
                                        }
                                        let kind =
                                            col_kinds.get(c).copied().unwrap_or(ColKind::Text);
                                        let col_label =
                                            col_labels.get(c).map(String::as_str).unwrap_or("");
                                        let raw = row.get(c).map(String::as_str).unwrap_or("");
                                        let trimmed = raw.trim();
                                        let rich_cell =
                                            rich_row_slice.and_then(|rr| rr.get(c));
                                        let is_blob_cell =
                                            matches!(rich_cell, Some(RichCell::SqlBlob { .. }));
                                        let cell_rect = egui::Rect::from_min_size(
                                            egui::pos2(cx, row_rect.top()),
                                            egui::vec2(w, row_h),
                                        );
                                        let cell_clip = cell_rect.intersect(body_clip);
                                        let is_selected_cell =
                                            is_selected_row && selected_col == Some(c);
                                        let is_active_match_cell = is_active_match_row
                                            && !filter_needle.is_empty()
                                            && contains_ignore_case(raw, &filter_needle);
                                        let inner_left = cell_rect.left() + 8.0_f32;
                                        let inner_right =
                                            (cell_rect.right() - 8.0_f32).max(inner_left);
                                        let inner_w = inner_right - inner_left;
                                        let width_bucket = (inner_w.max(1.0_f32) / 4.0_f32)
                                            .floor()
                                            .clamp(1.0_f32, u16::MAX as f32)
                                            as u16;
                                        let cached_wrap_w = ((width_bucket as f32) * 4.0_f32)
                                            .min(inner_w.max(1.0_f32))
                                            .max(1.0_f32);
                                        let cell_filter_rev = (filter_rev << 1)
                                            | u64::from(
                                                is_active_match_row && !filter_needle.is_empty(),
                                            );
                                        let cell_key = CellGalleyKey {
                                            row_i,
                                            col: c,
                                            width_bucket,
                                            dark,
                                            filter_rev: cell_filter_rev,
                                        };
                                        let cell_painter = ui.painter().with_clip_rect(cell_clip);
                                        if is_active_match_cell {
                                            cell_painter.rect_filled(
                                                cell_rect,
                                                CornerRadius::ZERO,
                                                cell_active_match_fill,
                                            );
                                        }

                                        let tooltip_kind = if matches!(
                                            rich_cell,
                                            Some(RichCell::SqlNull)
                                        ) {
                                            let base_null = null_galley.get_or_insert_with(|| {
                                                let mut job = egui::text::LayoutJob::default();
                                                job.append(
                                                    "NULL",
                                                    0.0_f32,
                                                    egui::TextFormat {
                                                        font_id: null_font.clone(),
                                                        color: p.muted,
                                                        ..Default::default()
                                                    },
                                                );
                                                ui.painter().layout_job(job)
                                            });
                                            let max_text_w = (inner_w - 10.0_f32).max(16.0_f32);
                                            let galley = if base_null.size().x <= max_text_w {
                                                Arc::clone(base_null)
                                            } else {
                                                let mut job = egui::text::LayoutJob::default();
                                                job.append(
                                                    "NULL",
                                                    0.0_f32,
                                                    egui::TextFormat {
                                                        font_id: null_font.clone(),
                                                        color: p.muted,
                                                        ..Default::default()
                                                    },
                                                );
                                                job.wrap.max_width = max_text_w;
                                                job.wrap.max_rows = 1;
                                                cell_painter.layout_job(job)
                                            };
                                            let size = egui::vec2(
                                                (galley.size().x + 10.0_f32)
                                                    .min(inner_w.max(24.0_f32)),
                                                (galley.size().y + 3.0_f32)
                                                    .clamp(16.0_f32, 19.0_f32),
                                            );
                                            let badge_rect = egui::Rect::from_min_size(
                                                egui::pos2(inner_left, center_y - size.y * 0.5_f32),
                                                size,
                                            );
                                            cell_painter.rect_filled(badge_rect, 4, null_fill);
                                            cell_painter.rect_stroke(
                                                badge_rect,
                                                4,
                                                null_stroke,
                                                egui::StrokeKind::Inside,
                                            );
                                            let pos = egui::pos2(
                                                badge_rect.left() + 5.0_f32,
                                                badge_rect.center().y - galley.size().y * 0.5_f32,
                                            );
                                            cell_painter.galley(pos, galley, p.muted);
                                            CellTooltipKind::SqlNull
                                        } else if let Some(RichCell::SqlBlob {
                                            total_bytes, ..
                                        }) = rich_cell
                                        {
                                            let is_open = expanded_blob_now
                                                == Some((header_offset + row_i, c));
                                            pill_buf.clear();
                                            let _ = write!(
                                                pill_buf,
                                                "BLOB · {}{}",
                                                DisplayByteSize(*total_bytes),
                                                if is_open { " ▾" } else { " ▸" }
                                            );
                                            paint_inline_pill_at(
                                                &cell_painter,
                                                inner_left,
                                                center_y,
                                                pill_buf.as_str(),
                                                if is_open {
                                                    pill_bold_font.clone()
                                                } else {
                                                    pill_font.clone()
                                                },
                                                if is_open { blob_active_fill } else { blob_fill },
                                                if is_open {
                                                    blob_active_stroke
                                                } else {
                                                    blob_stroke
                                                },
                                                if is_open { blob_active_fg } else { blob_fg },
                                                inner_w,
                                                None,
                                            );
                                            CellTooltipKind::SqlBlob {
                                                total_bytes: *total_bytes,
                                                is_open,
                                            }
                                        } else if trimmed.is_empty() {
                                            let dash = dash_galley.get_or_insert_with(|| {
                                                ui.painter().layout_no_wrap(
                                                    "—".to_owned(),
                                                    cell_text_font.clone(),
                                                    p.muted,
                                                )
                                            });
                                            let dx = if kind == ColKind::Numeric {
                                                (inner_right - dash.size().x).max(inner_left)
                                            } else {
                                                inner_left
                                            };
                                            cell_painter.galley(
                                                egui::pos2(dx, center_y - dash.size().y * 0.5_f32),
                                                Arc::clone(dash),
                                                p.muted,
                                            );
                                            CellTooltipKind::Empty
                                        } else if kind == ColKind::Numeric {
                                            let fg = if trimmed.starts_with('-') {
                                                neg_fg
                                            } else {
                                                p.text
                                            };
                                            let entry = cell_cache.get_or_insert_with(cell_key, || {
                                                let mut job = if !filter_needle.is_empty() {
                                                    highlighted_layout_job(
                                                        trimmed,
                                                        &filter_needle,
                                                        num_font.clone(),
                                                        fg,
                                                        row_hl_bg,
                                                        p,
                                                    )
                                                } else {
                                                    egui::text::LayoutJob::single_section(
                                                        trimmed.to_owned(),
                                                        egui::TextFormat {
                                                            font_id: num_font.clone(),
                                                            color: fg,
                                                            ..Default::default()
                                                        },
                                                    )
                                                };
                                                job.wrap =
                                                    egui::text::TextWrapping::truncate_at_width(
                                                        cached_wrap_w,
                                                    );
                                                CellGalleyEntry::Single {
                                                    galley: cell_painter.layout_job(job),
                                                    long_or_multi: false,
                                                }
                                            });
                                            if let CellGalleyEntry::Single { galley, .. } = entry {
                                                let tx = (inner_right - galley.size().x)
                                                    .max(inner_left);
                                                cell_painter.galley(
                                                    egui::pos2(
                                                        tx,
                                                        center_y - galley.size().y * 0.5_f32,
                                                    ),
                                                    Arc::clone(galley),
                                                    fg,
                                                );
                                            }
                                            CellTooltipKind::Numeric
                                        } else if kind == ColKind::Designator
                                            && is_designator_cell(trimmed)
                                        {
                                            let entry = cell_cache.get_or_insert_with(cell_key, || {
                                                let pill_hl = (!filter_needle.is_empty()).then_some(
                                                    (filter_needle.as_str(), row_hl_bg, p),
                                                );
                                                let mut pills = Vec::with_capacity(3);
                                                let mut overflow = None;
                                                let mut sim_x = 0.0_f32;
                                                let mut total_tokens = 0_usize;
                                                let mut fit = true;
                                                for tok in trimmed
                                                    .split(|ch: char| {
                                                        ch == ',' || ch.is_ascii_whitespace()
                                                    })
                                                    .map(str::trim)
                                                    .filter(|t| !t.is_empty())
                                                {
                                                    total_tokens += 1;
                                                    if fit && total_tokens <= 3 {
                                                        let avail = cached_wrap_w - sim_x;
                                                        if avail < 26.0_f32 {
                                                            fit = false;
                                                        } else {
                                                            let inner_max =
                                                                (avail - 12.0_f32).max(18.0_f32);
                                                            let mut job = if let Some((
                                                                needle,
                                                                hl_bg,
                                                                pal,
                                                            )) = pill_hl
                                                            {
                                                                highlighted_layout_job(
                                                                    tok,
                                                                    needle,
                                                                    pill_font.clone(),
                                                                    desig_fg,
                                                                    hl_bg,
                                                                    pal,
                                                                )
                                                            } else {
                                                                egui::text::LayoutJob::simple_singleline(
                                                                    tok.to_owned(),
                                                                    pill_font.clone(),
                                                                    desig_fg,
                                                                )
                                                            };
                                                            job.wrap.max_width = inner_max;
                                                            job.wrap.max_rows = 1;
                                                            let g = cell_painter.layout_job(job);
                                                            let drawn_w = (g.size().x + 11.0_f32)
                                                                .min(avail.max(24.0_f32));
                                                            pills.push(g);
                                                            sim_x += drawn_w + 4.0_f32;
                                                        }
                                                    }
                                                }
                                                if total_tokens > 3 {
                                                    let avail = cached_wrap_w - sim_x;
                                                    if avail >= 24.0_f32 {
                                                        pill_buf.clear();
                                                        let _ = write!(
                                                            pill_buf,
                                                            "+{}",
                                                            total_tokens - 3
                                                        );
                                                        let mut job =
                                                            egui::text::LayoutJob::simple_singleline(
                                                                pill_buf.as_str().to_owned(),
                                                                pill_font.clone(),
                                                                p.muted,
                                                            );
                                                        job.wrap.max_width =
                                                            (avail - 12.0_f32).max(18.0_f32);
                                                        job.wrap.max_rows = 1;
                                                        overflow = Some(cell_painter.layout_job(job));
                                                    }
                                                }
                                                CellGalleyEntry::Designator { pills, overflow }
                                            });
                                            if let CellGalleyEntry::Designator { pills, overflow } =
                                                entry
                                            {
                                                let mut pill_x = inner_left;
                                                for g in pills {
                                                    let avail = inner_right - pill_x;
                                                    if avail < 24.0_f32 {
                                                        break;
                                                    }
                                                    let drawn_w = paint_pill_with_galley(
                                                        &cell_painter,
                                                        pill_x,
                                                        center_y,
                                                        Arc::clone(g),
                                                        desig_fill,
                                                        desig_stroke,
                                                        desig_fg,
                                                        avail,
                                                    );
                                                    pill_x += drawn_w + 4.0_f32;
                                                }
                                                if let Some(ov) = overflow {
                                                    let avail = inner_right - pill_x;
                                                    if avail >= 24.0_f32 {
                                                        paint_pill_with_galley(
                                                            &cell_painter,
                                                            pill_x,
                                                            center_y,
                                                            Arc::clone(ov),
                                                            token_fill,
                                                            token_stroke,
                                                            p.muted,
                                                            avail,
                                                        );
                                                    }
                                                }
                                            }
                                            CellTooltipKind::Designator
                                        } else if kind == ColKind::CodeToken
                                            && !raw.contains(['\n', '\r'])
                                            && trimmed.chars().nth(40).is_none()
                                        {
                                            let entry = cell_cache.get_or_insert_with(cell_key, || {
                                                let inner_max =
                                                    (cached_wrap_w - 12.0_f32).max(18.0_f32);
                                                let mut job = if !filter_needle.is_empty() {
                                                    highlighted_layout_job(
                                                        trimmed,
                                                        &filter_needle,
                                                        pill_font.clone(),
                                                        p.text,
                                                        row_hl_bg,
                                                        p,
                                                    )
                                                } else {
                                                    egui::text::LayoutJob::simple_singleline(
                                                        trimmed.to_owned(),
                                                        pill_font.clone(),
                                                        p.text,
                                                    )
                                                };
                                                job.wrap.max_width = inner_max;
                                                job.wrap.max_rows = 1;
                                                CellGalleyEntry::Single {
                                                    galley: cell_painter.layout_job(job),
                                                    long_or_multi: false,
                                                }
                                            });
                                            if let CellGalleyEntry::Single { galley, .. } = entry {
                                                paint_pill_with_galley(
                                                    &cell_painter,
                                                    inner_left,
                                                    center_y,
                                                    Arc::clone(galley),
                                                    token_fill,
                                                    token_stroke,
                                                    p.text,
                                                    inner_w,
                                                );
                                            }
                                            CellTooltipKind::CodeToken
                                        } else {
                                            let entry = cell_cache.get_or_insert_with(cell_key, || {
                                                let long_or_multi = raw.contains(['\n', '\r'])
                                                    || raw.chars().nth(48).is_some();
                                                let display_str = if long_or_multi {
                                                    cell_excerpt(raw, 64)
                                                } else {
                                                    raw.to_owned()
                                                };
                                                let mut job = if !filter_needle.is_empty() {
                                                    highlighted_layout_job(
                                                        &display_str,
                                                        &filter_needle,
                                                        cell_text_font.clone(),
                                                        p.text,
                                                        row_hl_bg,
                                                        p,
                                                    )
                                                } else {
                                                    egui::text::LayoutJob::single_section(
                                                        display_str,
                                                        egui::TextFormat {
                                                            font_id: cell_text_font.clone(),
                                                            color: p.text,
                                                            ..Default::default()
                                                        },
                                                    )
                                                };
                                                job.wrap =
                                                    egui::text::TextWrapping::truncate_at_width(
                                                        cached_wrap_w,
                                                    );
                                                CellGalleyEntry::Single {
                                                    galley: cell_painter.layout_job(job),
                                                    long_or_multi,
                                                }
                                            });
                                            let long_or_multi = if let CellGalleyEntry::Single {
                                                galley,
                                                long_or_multi,
                                            } = entry
                                            {
                                                cell_painter.galley(
                                                    egui::pos2(
                                                        inner_left,
                                                        center_y - galley.size().y * 0.5_f32,
                                                    ),
                                                    Arc::clone(galley),
                                                    p.text,
                                                );
                                                *long_or_multi
                                            } else {
                                                false
                                            };
                                            CellTooltipKind::Text { long_or_multi }
                                        };

                                        let cell_resp = ui
                                            .interact(
                                                cell_rect,
                                                ui.id().with(("tbl-cell-hit", row_i, c)),
                                                egui::Sense::click(),
                                            )
                                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                                        let cell_resp = on_hover_text_lazy(cell_resp, || {
                                            match tooltip_kind {
                                                CellTooltipKind::SqlNull => format!(
                                                    "{col_label} · SQL NULL\nClick to select · Double-click to inspect record"
                                                ),
                                                CellTooltipKind::SqlBlob {
                                                    total_bytes,
                                                    is_open,
                                                } => format!(
                                                    "{col_label} · BLOB ({} bytes)\nClick to {} inline hex preview · Double-click to open record",
                                                    DisplayCount(total_bytes),
                                                    if is_open { "collapse" } else { "expand" }
                                                ),
                                                CellTooltipKind::Empty => format!(
                                                    "{col_label} · empty\nClick to select · Double-click to inspect record"
                                                ),
                                                CellTooltipKind::Numeric => format!(
                                                    "{col_label} · Click to select · Double-click for record · Right-click to copy"
                                                ),
                                                CellTooltipKind::Designator => format!(
                                                    "{}\nClick to select · Double-click for record · Right-click to copy",
                                                    hover_excerpt(trimmed, 1200)
                                                ),
                                                CellTooltipKind::CodeToken => format!(
                                                    "{trimmed}\nClick to select · Double-click for record · Right-click to copy"
                                                ),
                                                CellTooltipKind::Text {
                                                    long_or_multi: true,
                                                } => format!(
                                                    "{}\n\nClick to select · Double-click for record · Right-click to copy",
                                                    hover_excerpt(raw, 1200)
                                                ),
                                                CellTooltipKind::Text {
                                                    long_or_multi: false,
                                                } => format!(
                                                    "{col_label} · Click to select · Double-click for record · Right-click to copy"
                                                ),
                                            }
                                        });
                                        if is_selected_cell {
                                            ui.painter().rect_stroke(
                                                cell_rect,
                                                0,
                                                cell_selected_stroke,
                                                egui::StrokeKind::Inside,
                                            );
                                        } else if is_active_match_cell {
                                            ui.painter().rect_stroke(
                                                cell_rect,
                                                0,
                                                cell_active_match_stroke,
                                                egui::StrokeKind::Inside,
                                            );
                                        } else if cell_resp.hovered() {
                                            ui.painter().rect_stroke(
                                                cell_rect,
                                                0,
                                                cell_hover_stroke,
                                                egui::StrokeKind::Inside,
                                            );
                                        }
                                        if cell_resp.double_clicked() {
                                            open_record = Some((position, row_i, Some(c)));
                                        } else if cell_resp.clicked() {
                                            select_change =
                                                Some(Some((header_offset + row_i, Some(c))));
                                            if is_blob_cell {
                                                blob_toggle = Some((header_offset + row_i, c));
                                            }
                                        }
                                        cell_resp.context_menu(|ui| {
                                            if ui.button("Inspect field in record").clicked() {
                                                open_record = Some((position, row_i, Some(c)));
                                                ui.close();
                                            }
                                            if let Some(RichCell::SqlBlob { preview, .. }) =
                                                rich_cell
                                            {
                                                if ui.button("Toggle inline hex preview").clicked()
                                                {
                                                    blob_toggle = Some((header_offset + row_i, c));
                                                    ui.close();
                                                }
                                                if !preview.is_empty()
                                                    && ui.button("Copy BLOB hex").clicked()
                                                {
                                                    ui.ctx().copy_text(hex::encode(preview));
                                                    ui.close();
                                                }
                                            } else if !raw.is_empty()
                                                && ui.button("Copy full cell value").clicked()
                                            {
                                                ui.ctx().copy_text(raw.to_owned());
                                                ui.close();
                                            }
                                            if is_selected_row {
                                                if ui.button("Clear row selection").clicked() {
                                                    select_change = Some(None);
                                                    ui.close();
                                                }
                                            } else if ui.button("Select row in table").clicked() {
                                                select_change = Some(Some((
                                                    header_offset + row_i,
                                                    Some(c),
                                                )));
                                                ui.close();
                                            }
                                        });

                                        if col_pos + 1 < fields.len() {
                                            ui.painter().line_segment(
                                                [
                                                    egui::pos2(cell_rect.right(), row_rect.top()),
                                                    egui::pos2(
                                                        cell_rect.right(),
                                                        row_rect.bottom(),
                                                    ),
                                                ],
                                                col_div_stroke,
                                            );
                                        }
                                        cx += w;
                                    }
                                }
                            });
                        });

                    ui.visuals_mut().clip_rect_margin = prev_clip_margin;
                    if needs_hscroll {
                        ui.spacing_mut().scroll = prev_scroll;
                        ui.visuals_mut().widgets.inactive.fg_stroke.color = prev_inactive_fg;
                        ui.visuals_mut().widgets.hovered.fg_stroke.color = prev_hovered_fg;
                    }

                    // Compute exact horizontal clip & hidden column counts from `hscroll_out`.
                    let vp_rect = hscroll_out.inner_rect;
                    let h_offset = hscroll_out.state.offset.x;
                    let max_h_offset = (row_w - vp_rect.width()).max(0.0_f32);
                    let can_scroll_right =
                        needs_hscroll && max_h_offset > 2.0_f32 && h_offset < max_h_offset - 2.0_f32;
                    let can_scroll_left = needs_hscroll && h_offset > 2.0_f32;
                    let vp_right = h_offset + vp_rect.width();
                    let mut hidden_right_cols = 0_usize;
                    let mut hidden_left_cols = 0_usize;
                    if needs_hscroll {
                        let mut col_x = gutter_w;
                        for &w in col_widths {
                            if col_x + w > vp_right + 4.0_f32 {
                                hidden_right_cols += 1;
                            }
                            if col_x + 4.0_f32 < h_offset {
                                hidden_left_cols += 1;
                            }
                            col_x += w;
                        }
                    }

                    // Paint right-edge fade scrim + `+N cols ›` visual cue over clipped right edge.
                    if can_scroll_right && vp_rect.width() >= 80.0_f32 {
                        struct RightOverflowBadge {
                            rect: egui::Rect,
                            fill: Color32,
                            fg: Color32,
                            border: Color32,
                            galley: Arc<egui::Galley>,
                        }

                        let body_fade_w = 38.0_f32.min(vp_rect.width() * 0.25_f32);
                        let hdr_bot = (vp_rect.top() + header_h).min(vp_rect.bottom());
                        let hdr_scrim_bot = (hdr_bot - 1.0_f32).max(vp_rect.top());
                        // Flush to the card's right inner border (`inner_margin(1)` sits 1pt inside
                        // the 1pt `StrokeKind::Inside` frame border).
                        let fade_right = vp_rect.right().max(card_inner_right);
                        let card_border_inner_right = fade_right + 1.0_f32;
                        let scrim_clip = egui::Rect::from_min_max(
                            vp_rect.min,
                            egui::pos2(card_border_inner_right, vp_rect.bottom()),
                        )
                        .intersect(ui.clip_rect());
                        let scrim_painter = ui.painter().with_clip_rect(scrim_clip);

                        let paint_hfade = |r: egui::Rect, solid: Color32| {
                            if !r.is_finite() || r.width() <= 0.0_f32 || r.height() <= 0.0_f32 {
                                return;
                            }
                            let (cr, cg, cb) = (solid.r(), solid.g(), solid.b());
                            // Smooth 4-stop ease-in curve: feathered onset, rapid dissolve, 100% solid seal.
                            const STOPS: [(f32, u8); 4] = [
                                (0.00_f32, 0),
                                (0.36_f32, 64),
                                (0.72_f32, 204),
                                (1.00_f32, 255),
                            ];
                            let w = r.width();
                            let mut mesh = egui::Mesh::default();
                            mesh.reserve_vertices(8);
                            mesh.reserve_triangles(6);
                            for (idx, &(t, alpha)) in STOPS.iter().enumerate() {
                                let x = r.left() + w * t;
                                let col = if alpha == 0 {
                                    Color32::TRANSPARENT
                                } else if alpha == 255 {
                                    Color32::from_rgb(cr, cg, cb)
                                } else {
                                    Color32::from_rgba_unmultiplied(cr, cg, cb, alpha)
                                };
                                mesh.colored_vertex(egui::pos2(x, r.top()), col);
                                mesh.colored_vertex(egui::pos2(x, r.bottom()), col);
                                if idx > 0 {
                                    let prev = ((idx - 1) * 2) as u32;
                                    let curr = (idx * 2) as u32;
                                    mesh.add_triangle(prev, curr, curr + 1);
                                    mesh.add_triangle(prev, curr + 1, prev + 1);
                                }
                            }
                            scrim_painter.add(egui::Shape::mesh(mesh));
                        };

                        // Compute `+N cols ›` geometry before painting the header scrim so header
                        // text dissolves cleanly ahead of the badge rather than colliding with it.
                        let badge_layout = if hidden_right_cols > 0 && vp_rect.width() >= 140.0_f32
                        {
                            let badge_text = if hidden_right_cols == 1 {
                                "+1 col ›".to_owned()
                            } else {
                                format!("+{hidden_right_cols} cols ›")
                            };
                            let fill = p
                                .panel
                                .lerp_to_gamma(p.accent, if dark { 0.22_f32 } else { 0.14_f32 });
                            let fg = p.ink_on(p.accent, fill);
                            let border = p.accent.gamma_multiply(0.55_f32);
                            let galley = scrim_painter.layout_no_wrap(
                                badge_text,
                                FontId::new(10.5_f32, theme::font_mono_bold()),
                                fg,
                            );
                            let bw = galley.size().x + 10.0_f32;
                            let bh = 18.0_f32;
                            let rect = egui::Rect::from_min_size(
                                egui::pos2(
                                    fade_right - bw - 6.0_f32,
                                    vp_rect.top() + (header_h - bh) * 0.5_f32,
                                ),
                                egui::vec2(bw, bh),
                            );
                            Some(RightOverflowBadge {
                                rect,
                                fill,
                                fg,
                                border,
                                galley,
                            })
                        } else {
                            None
                        };

                        // Header scrim: solid `p.header` backing behind the badge flush to the
                        // card's right inner border, preceded by a 20px transparent → `p.header`
                        // gradient so scrolled header labels dissolve smoothly before `+N cols ›`.
                        if let Some(badge) = &badge_layout {
                            let solid_left = (badge.rect.left() - 4.0_f32).max(vp_rect.left());
                            let grad_left = (solid_left - 20.0_f32).max(vp_rect.left());
                            paint_hfade(
                                egui::Rect::from_min_max(
                                    egui::pos2(grad_left, vp_rect.top()),
                                    egui::pos2(solid_left, hdr_scrim_bot),
                                ),
                                p.header,
                            );
                            if solid_left < card_border_inner_right && hdr_scrim_bot > vp_rect.top()
                            {
                                scrim_painter.rect_filled(
                                    egui::Rect::from_min_max(
                                        egui::pos2(solid_left, vp_rect.top()),
                                        egui::pos2(card_border_inner_right, hdr_scrim_bot),
                                    ),
                                    CornerRadius {
                                        nw: 0,
                                        ne: 5,
                                        sw: 0,
                                        se: 0,
                                    },
                                    p.header,
                                );
                            }
                        } else {
                            let hdr_cap_w = 4.0_f32.min(body_fade_w * 0.25_f32);
                            let hdr_fade_left = (fade_right - body_fade_w).max(vp_rect.left());
                            let hdr_cap_left = (fade_right - hdr_cap_w).max(hdr_fade_left);
                            paint_hfade(
                                egui::Rect::from_min_max(
                                    egui::pos2(hdr_fade_left, vp_rect.top()),
                                    egui::pos2(hdr_cap_left, hdr_scrim_bot),
                                ),
                                p.header,
                            );
                            if hdr_cap_left < card_border_inner_right
                                && hdr_scrim_bot > vp_rect.top()
                            {
                                scrim_painter.rect_filled(
                                    egui::Rect::from_min_max(
                                        egui::pos2(hdr_cap_left, vp_rect.top()),
                                        egui::pos2(card_border_inner_right, hdr_scrim_bot),
                                    ),
                                    CornerRadius {
                                        nw: 0,
                                        ne: 5,
                                        sw: 0,
                                        se: 0,
                                    },
                                    p.header,
                                );
                            }
                        }
                        if hdr_bot > vp_rect.top() + 0.5_f32 {
                            scrim_painter.line_segment(
                                [
                                    egui::pos2(fade_right, hdr_bot - 0.5_f32),
                                    egui::pos2(card_border_inner_right, hdr_bot - 0.5_f32),
                                ],
                                Stroke::new(1.0_f32, p.border),
                            );
                        }

                        // Body right-edge fade: widened to 38px (clamped to 25% of viewport) with
                        // alpha ramping to 255 + solid `p.panel` trailing cap flush to the card's
                        // right inner border so clipped body text dissolves completely.
                        let body_cap_w = 2.0_f32.min(body_fade_w * 0.25_f32);
                        let body_fade_left = (fade_right - body_fade_w).max(vp_rect.left());
                        let body_cap_left = (fade_right - body_cap_w).max(body_fade_left);
                        paint_hfade(
                            egui::Rect::from_min_max(
                                egui::pos2(body_fade_left, hdr_bot),
                                egui::pos2(body_cap_left, vp_rect.bottom()),
                            ),
                            p.panel,
                        );
                        if body_cap_left < card_border_inner_right && vp_rect.bottom() > hdr_bot {
                            scrim_painter.rect_filled(
                                egui::Rect::from_min_max(
                                    egui::pos2(body_cap_left, hdr_bot),
                                    egui::pos2(card_border_inner_right, vp_rect.bottom()),
                                ),
                                CornerRadius::ZERO,
                                p.panel,
                            );
                        }

                        if let Some(badge) = badge_layout {
                            scrim_painter.rect(
                                badge.rect,
                                CornerRadius::same(4),
                                badge.fill,
                                Stroke::new(0.85_f32, badge.border),
                                egui::StrokeKind::Inside,
                            );
                            let galley_h = badge.galley.size().y;
                            scrim_painter.galley(
                                egui::pos2(
                                    badge.rect.left() + 5.0_f32,
                                    badge.rect.center().y - galley_h * 0.5_f32,
                                ),
                                badge.galley,
                                badge.fg,
                            );
                        }
                    }

                    // Compact 24px bottom footer inside the table card (`N rows × M cols` + scroll cue).
                    let footer_w = ui.available_width().max(1.0_f32);
                    let (footer_rect, _) = ui.allocate_exact_size(
                        egui::vec2(footer_w, footer_h),
                        egui::Sense::hover(),
                    );
                    let footer_bg = p.panel.lerp_to_gamma(p.header, 0.55_f32);
                    ui.painter().rect_filled(
                        footer_rect,
                        CornerRadius {
                            nw: 0,
                            ne: 0,
                            sw: 5,
                            se: 5,
                        },
                        footer_bg,
                    );
                    ui.painter().line_segment(
                        [
                            egui::pos2(footer_rect.left(), footer_rect.top() + 0.5_f32),
                            egui::pos2(footer_rect.right(), footer_rect.top() + 0.5_f32),
                        ],
                        Stroke::new(0.75_f32, p.hairline),
                    );

                    let mut next_h_offset: Option<f32> = None;
                    let footer_inner = footer_rect.shrink2(egui::vec2(10.0_f32, 0.0_f32));
                    let mut footer_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .id_salt("data-table-footer")
                            .max_rect(footer_inner)
                            .layout(egui::Layout::left_to_right(Align::Center)),
                    );
                    footer_ui.set_clip_rect(footer_rect.intersect(ui.clip_rect()));
                    footer_ui.spacing_mut().interact_size.y = 18.0_f32;
                    footer_ui.spacing_mut().button_padding = egui::vec2(5.0_f32, 0.0_f32);

                    let mut summary = if filtered {
                        format!(
                            "{} / {} × {}",
                            DisplayCount(count),
                            DisplayCounted(data.len(), "row", "rows"),
                            DisplayCounted(columns, "col", "cols"),
                        )
                    } else {
                        format!(
                            "{} × {}",
                            DisplayCounted(data.len(), "row", "rows"),
                            DisplayCounted(columns, "col", "cols"),
                        )
                    };
                    if pages > 1 {
                        let _ = write!(
                            summary,
                            " · rows {}–{}",
                            DisplayCount(page_start + 1),
                            DisplayCount(page_end),
                        );
                    }

                    egui::Sides::new()
                        .height(footer_h)
                        .shrink_left()
                        .spacing(8.0_f32)
                        .show(
                            &mut footer_ui,
                            |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(summary)
                                            .monospace()
                                            .size(11.0_f32)
                                            .color(p.muted),
                                    )
                                    .truncate()
                                    .selectable(false),
                                );
                            },
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 4.0_f32;
                                // Right-to-left order inside Sides right closure
                                if can_scroll_right && hidden_right_cols > 0 {
                                    let lbl = if hidden_right_cols == 1 {
                                        "+1 col →".to_owned()
                                    } else {
                                        format!("+{hidden_right_cols} cols →")
                                    };
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                design::mono_bold(lbl, 10.5_f32)
                                                    .color(p.ink_on(p.accent, footer_bg)),
                                            )
                                            .frame(false),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text(
                                            "Scroll right to reveal hidden columns (or drag horizontal scrollbar / Shift+Scroll)",
                                        )
                                        .clicked()
                                    {
                                        let step = (vp_rect.width() * 0.65_f32).max(120.0_f32);
                                        next_h_offset = Some((h_offset + step).min(max_h_offset));
                                    }
                                }
                                if can_scroll_left && hidden_left_cols > 0 {
                                    let lbl = if hidden_left_cols == 1 {
                                        "← 1 col".to_owned()
                                    } else {
                                        format!("← {hidden_left_cols} cols")
                                    };
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new(lbl)
                                                    .monospace()
                                                    .size(10.5_f32)
                                                    .color(p.muted),
                                            )
                                            .frame(false),
                                        )
                                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                                        .on_hover_text("Scroll left to earlier columns")
                                        .clicked()
                                    {
                                        let step = (vp_rect.width() * 0.65_f32).max(120.0_f32);
                                        next_h_offset = Some((h_offset - step).max(0.0_f32));
                                    }
                                }
                            },
                        );

                    if let Some(target_x) = next_h_offset {
                        let mut state = hscroll_out.state;
                        state.offset.x = target_x;
                        state.store(ui.ctx(), hscroll_out.id);
                        ui.ctx().request_repaint();
                    }
                });
            design::specimen_card_chrome(
                ui.painter(),
                table_resp.response.rect,
                6.0_f32,
                None,
                p,
                dark,
            );
            if let Some(target) = blob_toggle {
                if self.expanded_blob == Some(target) {
                    self.expanded_blob = None;
                    self.blob_hex_cache.clear();
                } else {
                    self.expanded_blob = Some(target);
                }
            }
            if let Some((b_raw_row, b_col)) = self.expanded_blob {
                if let Some(RichCell::SqlBlob {
                    total_bytes,
                    preview,
                }) = rich_rows
                    .and_then(|rr| rr.get(b_raw_row))
                    .and_then(|r| r.get(b_col))
                {
                    ui.add_space(6.0_f32);
                    let display_row = b_raw_row.saturating_sub(header_offset) + 1;
                    let col_name = column_label(rows, has_header, b_col);
                    let title = format!("Row {} · {col_name}", DisplayCount(display_row));
                    let mut close_blob = false;
                    render_blob_hex_preview(
                        ui,
                        &title,
                        b_raw_row,
                        b_col,
                        *total_bytes,
                        preview,
                        &mut self.blob_hex_cache,
                        p,
                        dark,
                        Some(&mut close_blob),
                    );
                    if close_blob {
                        self.expanded_blob = None;
                        self.blob_hex_cache.clear();
                    }
                }
            }
            if let Some((col, numeric)) = sort_toggle {
                self.order.toggle_column(col, numeric);
                self.filter_header = None;
                ui.ctx().request_repaint();
            }
            if let Some(change) = select_change {
                match change {
                    Some((raw_row, col)) => {
                        self.selected_row = Some(raw_row);
                        self.selected_col = col;
                        if let Some(pos) = raw_row
                            .checked_sub(header_offset)
                            .and_then(|data_idx| self.result_position(data_idx, indexed, data.len()))
                        {
                            self.record = pos;
                            self.page = pos / TABLE_PAGE;
                            if filtered {
                                self.active_match = pos;
                            }
                        }
                    }
                    None => {
                        self.selected_row = None;
                        self.selected_col = None;
                    }
                }
            }
            if let Some((pos, row_i, col)) = open_record {
                self.selected_row = Some(header_offset + row_i);
                self.selected_col = col;
                self.record = pos;
                self.page = pos / TABLE_PAGE;
                if filtered {
                    self.active_match = pos;
                }
                self.layout = Layout::Record;
                ui.ctx().request_repaint();
            }
        }
            });
    }
}

#[allow(clippy::too_many_arguments)]
fn render_record_value(
    ui: &mut Ui,
    cell: Option<&String>,
    rich: Option<&RichCell>,
    col_name: &str,
    raw_row: usize,
    col: usize,
    expanded_blob: &mut Option<(usize, usize)>,
    blob_hex_cache: &mut BlobHexCache,
    palette: theme::Palette,
    dark: bool,
    needle: &str,
) {
    if matches!(rich, Some(RichCell::SqlNull)) {
        paint_sql_null_badge(ui, palette, ui.available_width().max(64.0_f32));
        return;
    }
    if let Some(RichCell::SqlBlob {
        total_bytes,
        preview,
    }) = rich
    {
        let is_open = *expanded_blob == Some((raw_row, col));
        let mut label_buf = StackStr::<40>::new();
        let _ = write!(
            label_buf,
            "BLOB · {}{}",
            DisplayByteSize(*total_bytes),
            if is_open { " ▾" } else { " ▸" }
        );
        let fill = if is_open {
            palette.accent.gamma_multiply(if dark { 0.22_f32 } else { 0.16_f32 })
        } else {
            palette.blue.gamma_multiply(if dark { 0.16_f32 } else { 0.10_f32 })
        };
        let fg = if is_open {
            palette.ink(palette.accent)
        } else {
            palette.ink_on(palette.blue, fill)
        };
        if ui
            .add(
                egui::Button::new(design::mono_bold(label_buf.as_str(), 12.0_f32).color(fg))
                    .fill(fill)
                    .small(),
            )
            .on_hover_text("Toggle inline hex dump preview")
            .clicked()
        {
            if is_open {
                *expanded_blob = None;
                blob_hex_cache.clear();
            } else {
                *expanded_blob = Some((raw_row, col));
            }
        }
        if *expanded_blob == Some((raw_row, col)) {
            ui.add_space(4.0_f32);
            let mut close_blob = false;
            render_blob_hex_preview(
                ui,
                col_name,
                raw_row,
                col,
                *total_bytes,
                preview,
                blob_hex_cache,
                palette,
                dark,
                Some(&mut close_blob),
            );
            if close_blob {
                *expanded_blob = None;
                blob_hex_cache.clear();
            }
        }
        return;
    }
    match cell {
        None => {
            ui.label(
                RichText::new("No cell in this row")
                    .size(theme::SMALL_TEXT)
                    .color(palette.muted),
            );
        }
        Some(v) if v.is_empty() => {
            ui.label(
                RichText::new("Empty value")
                    .size(theme::SMALL_TEXT)
                    .color(palette.muted),
            );
        }
        Some(v) => {
            let trimmed = v.trim();
            let mono = is_numeric_cell(trimmed)
                || is_designator_cell(trimmed)
                || is_code_token_cell(trimmed);
            if !needle.is_empty() {
                let font_id = if mono {
                    FontId::monospace(theme::MONO_TEXT)
                } else {
                    FontId::proportional(theme::BODY_TEXT)
                };
                let hl_bg = palette
                    .amber
                    .gamma_multiply(if dark { 0.36_f32 } else { 0.30_f32 });
                let job = highlighted_layout_job(
                    v.as_str(),
                    needle,
                    font_id,
                    palette.text,
                    hl_bg,
                    palette,
                );
                ui.add(egui::Label::new(job).selectable(true).wrap());
            } else {
                let text = if mono {
                    RichText::new(v.as_str())
                        .monospace()
                        .size(theme::MONO_TEXT)
                        .color(palette.text)
                } else {
                    RichText::new(v.as_str())
                        .size(theme::BODY_TEXT)
                        .color(palette.text)
                };
                ui.add(egui::Label::new(text).selectable(true).wrap());
            }
        }
    }
}

/// A vertical reading surface for wide registers, including long filenames and
/// hashes. Labels are presentation; copying always takes the parsed cell verbatim.
#[allow(clippy::too_many_arguments)]
fn record_sheet(
    ui: &mut Ui,
    index: usize,
    row: &[String],
    rich_row: Option<&[RichCell]>,
    columns: usize,
    rows: &[Vec<String>],
    has_header: bool,
    first: Option<usize>,
    selected_cell: bool,
    expanded_blob: &mut Option<(usize, usize)>,
    blob_hex_cache: &mut BlobHexCache,
    raw_row: usize,
    needle: &str,
) -> bool {
    let dark = ui.visuals().dark_mode;
    let palette = theme::palette(ui);
    let populated = (0..columns)
        .filter(|&c| {
            let is_null = matches!(
                rich_row.and_then(|rr| rr.get(c)),
                Some(RichCell::SqlNull)
            );
            !is_null && row.get(c).is_some_and(|v| !v.is_empty())
        })
        .count();
    let focus_fill = palette
        .panel
        .lerp_to_gamma(palette.selection, if dark { 0.34_f32 } else { 0.38_f32 });
    let focus_stroke = Stroke::new(1.0_f32, palette.accent.gamma_multiply(0.45_f32));
    let mut clear_focus = false;
    egui::ScrollArea::vertical()
        .id_salt(("record-sheet", index))
        .auto_shrink([false, true])
        .show(ui, |ui| {
            let sheet = egui::Frame::new()
                .fill(palette.panel)
                .stroke(Stroke::new(1.0_f32, palette.border))
                .inner_margin(12)
                .corner_radius(6)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width().max(1.0_f32));
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            design::semibold(
                                format!("Row {}", DisplayCount(index + 1)),
                                theme::BODY_TEXT,
                            )
                            .color(palette.text),
                        );
                        let mut pop_buf = StackStr::<80>::new();
                        let _ = write!(
                            pop_buf,
                            "{} / {} populated",
                            DisplayCount(populated),
                            DisplayCounted(columns, "field", "fields")
                        );
                        telemetry_pill(ui, pop_buf.as_str(), palette.muted, palette);
                        if ui
                            .small_button("Copy row")
                            .on_hover_text("Copy all fields in this row as tab-separated text")
                            .clicked()
                        {
                            ui.ctx().copy_text(row.join("\t"));
                        }
                    });
                    for c in first.into_iter().chain((0..columns).filter(|&c| first != Some(c))) {
                        let is_first = first == Some(c);
                        let name = column_label(rows, has_header, c);
                        let cell = row.get(c);
                        let rich = rich_row.and_then(|rr| rr.get(c));
                        if is_first && selected_cell {
                            ui.add_space(6.0_f32);
                            let plate = egui::Frame::new()
                                .fill(focus_fill)
                                .stroke(focus_stroke)
                                .corner_radius(5)
                                .inner_margin(egui::Margin::symmetric(10, 8))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width().max(1.0_f32));
                                    ui.horizontal_wrapped(|ui| {
                                        ui.add(
                                            egui::Label::new(
                                                design::semibold(name.as_ref(), theme::SMALL_TEXT)
                                                    .color(palette.ink(palette.accent)),
                                            )
                                            .wrap(),
                                        );
                                        telemetry_pill(
                                            ui,
                                            "Selected cell",
                                            palette.ink(palette.accent),
                                            palette,
                                        );
                                        if let Some(value) = cell {
                                            if !matches!(
                                                rich,
                                                Some(RichCell::SqlNull | RichCell::SqlBlob { .. })
                                            ) && on_hover_text_lazy(
                                                ui.small_button("Copy"),
                                                || format!("Copy {name}"),
                                            )
                                            .clicked()
                                            {
                                                ui.ctx().copy_text(value.clone());
                                            }
                                        }
                                        if ui
                                            .small_button("×")
                                            .on_hover_text("Unpin selected field")
                                            .clicked()
                                        {
                                            clear_focus = true;
                                        }
                                    });
                                    ui.add_space(2.0_f32);
                                    render_record_value(
                                        ui,
                                        cell,
                                        rich,
                                        name.as_ref(),
                                        raw_row,
                                        c,
                                        expanded_blob,
                                        blob_hex_cache,
                                        palette,
                                        dark,
                                        needle,
                                    );
                                });
                            let rail = egui::Rect::from_min_max(
                                egui::pos2(
                                    plate.response.rect.left() + 1.0_f32,
                                    plate.response.rect.top() + 4.0_f32,
                                ),
                                egui::pos2(
                                    plate.response.rect.left() + 3.5_f32,
                                    plate.response.rect.bottom() - 4.0_f32,
                                ),
                            );
                            if rail.height() > 1.0_f32 {
                                ui.painter().rect_filled(rail, 1, palette.accent);
                            }
                        } else {
                            ui.separator();
                            ui.horizontal_wrapped(|ui| {
                                let field_label_rt = if is_first {
                                    design::semibold(name.as_ref(), theme::SMALL_TEXT)
                                        .color(palette.ink(palette.accent))
                                } else {
                                    design::medium(name.as_ref(), theme::SMALL_TEXT)
                                        .color(palette.muted)
                                };
                                ui.add(egui::Label::new(field_label_rt).wrap());
                                if is_first {
                                    telemetry_pill(ui, "Sorted", palette.muted, palette);
                                }
                                if let Some(value) = cell {
                                    if !matches!(
                                        rich,
                                        Some(RichCell::SqlNull | RichCell::SqlBlob { .. })
                                    ) && on_hover_text_lazy(ui.small_button("Copy"), || {
                                        format!("Copy {name}")
                                    })
                                    .clicked()
                                    {
                                        ui.ctx().copy_text(value.clone());
                                    }
                                }
                            });
                            render_record_value(
                                ui,
                                cell,
                                rich,
                                name.as_ref(),
                                raw_row,
                                c,
                                expanded_blob,
                                blob_hex_cache,
                                palette,
                                dark,
                                needle,
                            );
                        }
                    }
                });
            design::specimen_card_chrome(
                ui.painter(),
                sheet.response.rect,
                6.0_f32,
                Some(palette.accent),
                palette,
                dark,
            );
            let safe = crate::desktop::renderers::shell::hud_safe_zones(ui.ctx());
            if safe.bottom_right_height > 0.0_f32 {
                ui.add_space(safe.bottom_right_height);
            }
        });
    clear_focus
}

fn plot_series_colors(p: theme::Palette) -> [Color32; 8] {
    [
        p.ink_on(theme::BLUE, p.field),
        p.ink_on(p.accent, p.field),
        p.ink_on(theme::GREEN, p.field),
        p.ink_on(p.amber, p.field),
        p.ink_on(theme::BLUE.lerp_to_gamma(p.accent, 0.50_f32), p.field),
        p.ink_on(theme::GREEN.lerp_to_gamma(theme::BLUE, 0.48_f32), p.field),
        p.ink_on(p.amber.lerp_to_gamma(p.accent, 0.52_f32), p.field),
        p.ink_on(p.muted.lerp_to_gamma(theme::GREEN, 0.45_f32), p.field),
    ]
}

#[allow(clippy::too_many_arguments)]
fn plot(
    ui: &mut Ui,
    series: &[(String, Vec<Option<[f64; 2]>>)],
    stats: &PlotSeriesStats,
    series_gen: u64,
    x_label: &str,
    height: f32,
    state: &mut PlotState,
) {
    let p = theme::palette(ui);
    let colors = plot_series_colors(p);
    let log_y = state.log_y;
    let non_positive_y = if log_y { stats.non_positive_y } else { 0 };
    let bounds = if log_y { stats.log } else { stats.linear };
    let Some(PlotAxisBounds { min, max, scale }) = bounds else {
        if log_y && stats.total_finite > 0 {
            ui.horizontal_wrapped(|ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Log Y scale requires positive values (> 0). All selected Y values are zero or negative.",
                        )
                        .size(theme::SMALL_TEXT)
                        .color(p.muted),
                    )
                    .wrap(),
                );
                if ui.small_button("Switch to linear Y").clicked() {
                    state.log_y = false;
                    state.reset_view();
                }
            });
        } else {
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Choose columns containing finite numbers to plot. Units come from your column names.",
                    )
                    .size(theme::SMALL_TEXT)
                    .color(p.muted),
                )
                .wrap(),
            );
        }
        return;
    };
    let outer_w = ui.available_width().max(1.0_f32);
    let (outer, _) = ui.allocate_exact_size(egui::vec2(outer_w, height), egui::Sense::hover());
    let left_pad = 72.0_f32.min(outer.width() * 0.35_f32);
    let right_pad = 18.0_f32;
    let top_pad = 14.0_f32;
    let bottom_pad = 44.0_f32;
    if outer.width() <= left_pad + right_pad + 32.0_f32
        || outer.height() <= top_pad + bottom_pad + 24.0_f32
    {
        let painter = ui.painter().with_clip_rect(outer);
        painter.rect_filled(outer, 6, p.panel);
        painter.rect_stroke(
            outer,
            6,
            egui::Stroke::new(1.0_f32, p.border),
            egui::StrokeKind::Inside,
        );
        painter.text(
            outer.center(),
            egui::Align2::CENTER_CENTER,
            "Widen pane to view plot",
            egui::FontId::proportional(theme::SMALL_TEXT),
            p.muted,
        );
        return;
    }
    let rect = egui::Rect::from_min_max(
        outer.min + egui::vec2(left_pad, top_pad),
        outer.max - egui::vec2(right_pad, bottom_pad),
    );

    // Precompute the floating 24px translucent top-right HUD pill bounds so canvas gestures
    // never fight clicks or hovers over `[Fit | Log Y]`.
    let hud_font = FontId::new(11.5_f32, theme::font_semibold());
    let transformed = state.is_transformed();
    let fit_label: Cow<'static, str> = if transformed {
        Cow::Owned(format!(
            "Fit {:.1}×",
            state.zoom_display().clamp(0.1, 9999.0)
        ))
    } else {
        Cow::Borrowed("Fit")
    };
    let fit_w = ui
        .painter()
        .layout_no_wrap(fit_label.as_ref().to_owned(), hud_font.clone(), p.text)
        .size()
        .x
        + 12.0_f32;
    let log_w = ui
        .painter()
        .layout_no_wrap("Log Y".to_owned(), hud_font, p.text)
        .size()
        .x
        + 12.0_f32;
    let safe = crate::desktop::renderers::shell::hud_safe_zones(ui.ctx());
    let hud_h = 24.0_f32;
    let hud_w = fit_w + log_w + 20.0_f32;
    let hud_top = rect.top() + 6.0_f32 + safe.top_right_inset;
    let show_hud = rect.width() >= hud_w + 16.0_f32
        && rect.height() >= hud_h + 16.0_f32 + safe.top_right_inset;
    let hud_rect = egui::Rect::from_min_size(
        egui::pos2((rect.right() - hud_w - 6.0_f32).max(rect.left() + 4.0_f32), hud_top),
        egui::vec2(hud_w, hud_h),
    );
    let pointer_in_hud = show_hud
        && ui
            .ctx()
            .pointer_hover_pos()
            .is_some_and(|pos| hud_rect.contains(pos));

    let mut response = ui.interact(
        outer,
        ui.id().with("data-plot-canvas"),
        egui::Sense::click_and_drag(),
    );

    // Interactive left-drag pan, scroll-wheel / pinch zoom around cursor, and double-click reset.
    if !pointer_in_hud && response.dragged_by(egui::PointerButton::Primary) {
        response = response.on_hover_cursor(egui::CursorIcon::Grabbing);
        let delta = ui.input(|i| i.pointer.delta());
        if delta.x.abs() > 0.0_f32 || delta.y.abs() > 0.0_f32 {
            let span_x = state.x_range[1] - state.x_range[0];
            let span_y = state.y_range[1] - state.y_range[0];
            let dx = -(f64::from(delta.x) / f64::from(rect.width().max(1.0_f32))) * span_x;
            let dy = (f64::from(delta.y) / f64::from(rect.height().max(1.0_f32))) * span_y;
            state.x_range[0] += dx;
            state.x_range[1] += dx;
            state.y_range[0] += dy;
            state.y_range[1] += dy;
        }
    } else if !pointer_in_hud && response.hover_pos().is_some_and(|c| rect.contains(c)) {
        response = response.on_hover_cursor(egui::CursorIcon::Grab);
    }
    if !pointer_in_hud
        && response.hovered()
        && response.hover_pos().is_some_and(|c| rect.contains(c))
    {
        let (scroll_y, zoom_pinch, modifiers) =
            ui.input(|i| (i.smooth_scroll_delta.y, i.zoom_delta(), i.modifiers));
        let zoom_factor = if zoom_pinch.is_finite() && (zoom_pinch - 1.0_f32).abs() > 1e-3_f32 {
            f64::from(zoom_pinch)
        } else if scroll_y.is_finite() && scroll_y.abs() > 0.01_f32 {
            (f64::from(scroll_y) * 0.0028_f64).exp()
        } else {
            1.0_f64
        };
        if (zoom_factor - 1.0_f64).abs() > 1e-4_f64 {
            let cursor = response.hover_pos().unwrap_or(rect.center());
            let fx = ((cursor.x - rect.left()) / rect.width().max(1.0_f32))
                .clamp(0.0_f32, 1.0_f32) as f64;
            let fy = ((rect.bottom() - cursor.y) / rect.height().max(1.0_f32))
                .clamp(0.0_f32, 1.0_f32) as f64;
            if !modifiers.alt {
                let span = state.x_range[1] - state.x_range[0];
                let anchor = state.x_range[0] + fx * span;
                let next_span = (span / zoom_factor).clamp(1e-5_f64, 50.0_f64);
                state.x_range = [anchor - fx * next_span, anchor + (1.0_f64 - fx) * next_span];
            }
            if !modifiers.shift {
                let span = state.y_range[1] - state.y_range[0];
                let anchor = state.y_range[0] + fy * span;
                let next_span = (span / zoom_factor).clamp(1e-5_f64, 50.0_f64);
                state.y_range = [anchor - fy * next_span, anchor + (1.0_f64 - fy) * next_span];
            }
            ui.input_mut(|i| {
                i.smooth_scroll_delta.y = 0.0_f32;
                i.raw_scroll_delta.y = 0.0_f32;
            });
        }
    }
    if !pointer_in_hud && response.double_clicked() {
        state.reset_view();
    }

    let base_span_x = max[0] - min[0];
    let base_span_y = max[1] - min[1];
    let vmin = [
        min[0] + base_span_x * state.x_range[0],
        min[1] + base_span_y * state.y_range[0],
    ];
    let vmax = [
        min[0] + base_span_x * state.x_range[1],
        min[1] + base_span_y * state.y_range[1],
    ];
    let vspan_x = (vmax[0] - vmin[0]).max(1e-12_f64);
    let vspan_y = (vmax[1] - vmin[1]).max(1e-12_f64);

    let painter = ui.painter().with_clip_rect(outer);
    painter.rect_filled(outer, 6, p.panel);
    painter.rect_stroke(
        outer,
        6,
        egui::Stroke::new(1.0_f32, p.border),
        egui::StrokeKind::Inside,
    );
    painter.rect_filled(rect, 2, p.field);
    let tick_font = egui::FontId::monospace(11.0_f32);
    let grid_stroke = egui::Stroke::new(1.0_f32, p.border.gamma_multiply(0.55_f32));
    for i in 0..=4_usize {
        let t = i as f32 / 4.0_f32;
        let y = rect.bottom() - rect.height() * t;
        painter.line_segment(
            [egui::pos2(rect.left(), y), egui::pos2(rect.right(), y)],
            grid_stroke,
        );
        let raw_y = (vmin[1] + vspan_y * t as f64) * scale[1];
        let tick_val = if log_y { 10.0_f64.powf(raw_y) } else { raw_y };
        painter.text(
            egui::pos2(rect.left() - 6.0_f32, y),
            egui::Align2::RIGHT_CENTER,
            format_tick(tick_val),
            tick_font.clone(),
            p.muted,
        );
    }
    let x_steps: usize = if rect.width() < 260.0_f32 { 2 } else { 4 };
    for i in 0..=x_steps {
        let t = i as f32 / x_steps as f32;
        let x = rect.left() + rect.width() * t;
        if i > 0 && i < x_steps {
            painter.line_segment(
                [egui::pos2(x, rect.top()), egui::pos2(x, rect.bottom())],
                grid_stroke,
            );
        }
        let align = if i == 0 {
            egui::Align2::LEFT_TOP
        } else if i == x_steps {
            egui::Align2::RIGHT_TOP
        } else {
            egui::Align2::CENTER_TOP
        };
        let value = (vmin[0] + vspan_x * t as f64) * scale[0];
        painter.text(
            egui::pos2(x, rect.bottom() + 6.0_f32),
            align,
            format_tick(value),
            tick_font.clone(),
            p.muted,
        );
    }
    painter.rect_stroke(
        rect,
        2,
        egui::Stroke::new(1.0_f32, p.border),
        egui::StrokeKind::Inside,
    );
    let x_caption: Cow<'_, str> = if log_y {
        Cow::Owned(format!("{x_label}  ·  Log₁₀ Y"))
    } else {
        Cow::Borrowed(x_label)
    };
    let x_galley = egui::WidgetText::from(
        design::medium(x_caption.as_ref(), theme::SMALL_TEXT).color(p.muted),
    )
    .into_galley(
        ui,
        Some(egui::TextWrapMode::Truncate),
        rect.width().max(1.0_f32),
        egui::TextStyle::Small,
    );
    let x_pos = egui::pos2(
        rect.center().x - x_galley.size().x * 0.5_f32,
        outer.bottom() - x_galley.size().y - 5.0_f32,
    );
    painter.galley(x_pos, x_galley, p.muted);

    let x_scale = f64::from(rect.width()) / vspan_x;
    let y_scale = f64::from(rect.height()) / vspan_y;
    let position = |point: [f64; 2]| -> Option<egui::Pos2> {
        let uy = if log_y {
            if point[1] <= 0.0_f64 {
                return None;
            }
            point[1].log10()
        } else {
            point[1] / scale[1]
        };
        if !uy.is_finite() {
            return None;
        }
        let px = rect.left() + ((point[0] / scale[0] - vmin[0]) * x_scale) as f32;
        let py = rect.bottom() - ((uy - vmin[1]) * y_scale) as f32;
        if px.is_finite() && py.is_finite() {
            Some(egui::pos2(px, py))
        } else {
            None
        }
    };
    let mut nearest: Option<(f32, &str, egui::Color32, [f64; 2], egui::Pos2)> = None;
    let hover = (!pointer_in_hud)
        .then(|| response.hover_pos().filter(|cursor| rect.contains(*cursor)))
        .flatten();
    let pixels = ui.ctx().pixels_per_point();
    let plot_painter = ui.painter().with_clip_rect(rect);
    let hover_bounds = rect.expand(12.0_f32);
    let dot_bounds = rect.expand(4.0_f32);

    let geom_key = PlotGeomKey {
        series_gen,
        rect_bits: [
            rect.min.x.to_bits(),
            rect.min.y.to_bits(),
            rect.max.x.to_bits(),
            rect.max.y.to_bits(),
        ],
        pixels_bits: pixels.to_bits(),
        x_range_bits: [state.x_range[0].to_bits(), state.x_range[1].to_bits()],
        y_range_bits: [state.y_range[0].to_bits(), state.y_range[1].to_bits()],
        log_y,
    };

    if state.geom_cache.key != Some(geom_key) {
        state.geom_cache.polylines.clear();
        state.geom_cache.dots.clear();
        let max_dense_pts = ((rect.width() * pixels).ceil() as usize).saturating_mul(4);
        for (n, (label, values)) in series.iter().enumerate() {
            let color = colors[n % colors.len()];
            for segment in values
                .split(Option::is_none)
                .filter(|segment| !segment.is_empty())
            {
                let dense = segment.len() as f32 > rect.width() * pixels;
                let init_cap = if dense {
                    max_dense_pts.min(segment.len())
                } else {
                    segment.len()
                };
                let mut line = Vec::with_capacity(init_cap);
                let mut bin = PixelColumn::default();
                for (i, value) in segment.iter().flatten().enumerate() {
                    let Some(point) = position(*value) else {
                        bin.flush(&mut line);
                        if line.len() > 1 {
                            state
                                .geom_cache
                                .polylines
                                .push((n, std::mem::take(&mut line)));
                        } else {
                            line.clear();
                        }
                        continue;
                    };
                    if dense {
                        let bin_x = (point.x * pixels)
                            .clamp(-1e9_f32, 1e9_f32)
                            .floor() as i64;
                        bin.push(i, point, bin_x, &mut line);
                    } else {
                        if dot_bounds.contains(point) {
                            state.geom_cache.dots.push((n, point));
                        }
                        line.push(point);
                    }
                    if let Some(cursor) = hover {
                        if hover_bounds.contains(point) {
                            let distance = cursor.distance_sq(point);
                            if nearest.as_ref().is_none_or(|item| distance < item.0) {
                                nearest = Some((distance, label, color, *value, point));
                            }
                        }
                    }
                }
                bin.flush(&mut line);
                if line.len() > 1 {
                    state.geom_cache.polylines.push((n, line));
                }
            }
        }
        state.geom_cache.key = Some(geom_key);
    } else if let Some(cursor) = hover {
        let hb_left = hover_bounds.left();
        let hb_right = hover_bounds.right();
        let hb_top = hover_bounds.top();
        let hb_bottom = hover_bounds.bottom();
        for (n, (label, values)) in series.iter().enumerate() {
            let color = colors[n % colors.len()];
            for value in values.iter().flatten() {
                let px = rect.left() + ((value[0] / scale[0] - vmin[0]) * x_scale) as f32;
                if !px.is_finite() || px < hb_left || px > hb_right {
                    continue;
                }
                let dx = cursor.x - px;
                let dx_sq = dx * dx;
                if nearest.as_ref().is_some_and(|item| dx_sq >= item.0) {
                    continue;
                }
                let uy = if log_y {
                    if value[1] <= 0.0_f64 {
                        continue;
                    }
                    value[1].log10()
                } else {
                    value[1] / scale[1]
                };
                if !uy.is_finite() {
                    continue;
                }
                let py = rect.bottom() - ((uy - vmin[1]) * y_scale) as f32;
                if !py.is_finite() || py < hb_top || py > hb_bottom {
                    continue;
                }
                let dy = cursor.y - py;
                let distance = dx_sq + dy * dy;
                if nearest.as_ref().is_none_or(|item| distance < item.0) {
                    nearest = Some((distance, label, color, *value, egui::pos2(px, py)));
                }
            }
        }
    }

    for &(n, point) in &state.geom_cache.dots {
        let color = colors[n % colors.len()];
        plot_painter.circle_filled(point, 2.0_f32, color);
    }
    for (n, line) in &state.geom_cache.polylines {
        let color = colors[*n % colors.len()];
        plot_painter.add(egui::Shape::line(
            line.clone(),
            egui::Stroke::new(1.5_f32, color),
        ));
    }

    if let Some((_, label, color, value, point)) = nearest {
        let guide = Stroke::new(0.75_f32, p.muted.gamma_multiply(0.45_f32));
        plot_painter.line_segment(
            [egui::pos2(point.x, rect.top()), egui::pos2(point.x, rect.bottom())],
            guide,
        );
        plot_painter.line_segment(
            [egui::pos2(rect.left(), point.y), egui::pos2(rect.right(), point.y)],
            guide,
        );
        plot_painter.circle_filled(point, 3.5_f32, color);
        plot_painter.circle_stroke(point, 5.5_f32, Stroke::new(1.2_f32, p.text));
        let y_suffix = if log_y { " (log Y)" } else { "" };
        on_hover_text_lazy(response, || {
            format!(
                "{label}\n{x_label}: {}\nValue{y_suffix}: {}\nScroll to zoom · Drag to pan · Double-click to fit",
                value[0], value[1]
            )
        });
    } else if !pointer_in_hud {
        response.on_hover_text("Scroll to zoom · Drag to pan · Double-click to fit");
    }
    let tick = 6.0_f32;
    let tick_stroke = Stroke::new(1.0_f32, p.accent.gamma_multiply(0.55_f32));
    for (cx, cy, dx, dy) in [
        (rect.left(), rect.top(), tick, tick),
        (rect.right(), rect.top(), -tick, tick),
        (rect.left(), rect.bottom(), tick, -tick),
        (rect.right(), rect.bottom(), -tick, -tick),
    ] {
        painter.line_segment(
            [egui::pos2(cx, cy), egui::pos2(cx + dx, cy)],
            tick_stroke,
        );
        painter.line_segment(
            [egui::pos2(cx, cy), egui::pos2(cx, cy + dy)],
            tick_stroke,
        );
    }

    // Floating 24px translucent top-right HUD pill `[Fit | Log Y]` inside the plot canvas.
    if show_hud {
        let hud_bg = if p.dark {
            Color32::from_rgba_unmultiplied(p.header.r(), p.header.g(), p.header.b(), 218)
        } else {
            Color32::from_rgba_unmultiplied(p.panel.r(), p.panel.g(), p.panel.b(), 226)
        };
        painter.rect_filled(hud_rect, 6.0_f32, hud_bg);
        painter.rect_stroke(
            hud_rect,
            6.0_f32,
            Stroke::new(0.75_f32, p.border.gamma_multiply(0.92_f32)),
            egui::StrokeKind::Inside,
        );
        let hud_inner = hud_rect.shrink2(egui::vec2(4.0_f32, 2.0_f32));
        let mut hud_ui = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("plot-hud-pill")
                .max_rect(hud_inner)
                .layout(egui::Layout::left_to_right(Align::Center)),
        );
        hud_ui.set_clip_rect(hud_rect.intersect(ui.clip_rect()));
        hud_ui.spacing_mut().interact_size.y = 20.0_f32;
        hud_ui.spacing_mut().button_padding = egui::vec2(5.0_f32, 1.0_f32);
        hud_ui.spacing_mut().item_spacing.x = 3.0_f32;

        let fit_fg = if transformed { p.ink(p.accent) } else { p.muted };
        let fit_rt = if transformed {
            design::semibold(fit_label.as_ref(), 11.5_f32).color(fit_fg)
        } else {
            design::medium(fit_label.as_ref(), 11.5_f32).color(fit_fg)
        };
        if hud_ui
            .add(
                egui::Button::new(fit_rt)
                    .small()
                    .frame_when_inactive(false)
                    .corner_radius(4),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Reset pan and zoom to fit all data (or double-click plot)")
            .clicked()
        {
            state.reset_view();
        }
        let div_x = hud_ui.cursor().min.x + 1.0_f32;
        hud_ui.painter().line_segment(
            [
                egui::pos2(div_x, hud_rect.top() + 5.0_f32),
                egui::pos2(div_x, hud_rect.bottom() - 5.0_f32),
            ],
            Stroke::new(0.75_f32, p.hairline),
        );
        hud_ui.add_space(3.0_f32);

        let log_active = state.log_y;
        let log_fill = if log_active {
            p.selection
        } else {
            Color32::TRANSPARENT
        };
        let log_fg = if log_active {
            p.ink_on(p.accent, log_fill)
        } else {
            p.muted
        };
        let log_rt = if log_active {
            design::semibold("Log Y", 11.5_f32).color(log_fg)
        } else {
            design::medium("Log Y", 11.5_f32).color(log_fg)
        };
        if hud_ui
            .add(
                egui::Button::new(log_rt)
                    .small()
                    .fill(log_fill)
                    .frame_when_inactive(log_active)
                    .corner_radius(4),
            )
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(
                "Toggle base-10 logarithmic vertical scale (positive values only)",
            )
            .clicked()
        {
            state.log_y = !state.log_y;
            state.reset_view();
        }
    }
    let missing = stats.missing;
    if missing > 0 || non_positive_y > 0 {
        ui.add_space(4.0_f32);
        let mut notes = String::with_capacity(128);
        if missing > 0 {
            if missing == 1 {
                notes.push_str("1 missing or nonnumeric value is shown as a gap. ");
            } else {
                let _ = write!(
                    notes,
                    "{} missing or nonnumeric values are shown as gaps. ",
                    DisplayCount(missing)
                );
            }
        }
        if non_positive_y > 0 {
            let _ = write!(
                notes,
                "{} non-positive Y {} omitted in Log Y scale. ",
                DisplayCount(non_positive_y),
                if non_positive_y == 1 { "value" } else { "values" }
            );
        }
        notes.push_str("Points follow file order.");
        ui.add(
            egui::Label::new(
                RichText::new(notes)
                    .size(theme::SMALL_TEXT)
                    .color(p.muted),
            )
            .wrap(),
        );
    }
}

fn cell_excerpt(text: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(max_chars.min(text.len()) + 3);
    let mut count = 0_usize;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if count >= max_chars {
            let next = if ch == '\r' || ch == '\n' { ' ' } else { ch };
            return super::document::truncate_head(out, Some(next), max_chars);
        }
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push(' ');
            count += 1;
        } else if ch == '\n' {
            out.push(' ');
            count += 1;
        } else {
            out.push(ch);
            count += 1;
        }
    }
    out
}

fn hover_excerpt(text: &str, max_chars: usize) -> String {
    let Some((byte_idx, next)) = text.char_indices().nth(max_chars) else {
        return text.to_owned();
    };
    let mut out = super::document::truncate_head(text[..byte_idx].to_owned(), Some(next), max_chars);
    out.push_str("\n\nOpen the row record or right-click to copy the full value.");
    out
}

fn format_tick(v: f64) -> String {
    if !v.is_finite() {
        return String::new();
    }
    let abs = v.abs();
    if abs < 1e-12_f64 {
        "0".to_owned()
    } else if !(1e-2_f64..1e5_f64).contains(&abs) {
        format!("{v:.2e}")
    } else if (v - v.round()).abs() < 1e-6_f64 {
        format!("{:.0}", v)
    } else if abs >= 100.0_f64 {
        format!("{v:.1}")
    } else if abs >= 1.0_f64 {
        format!("{v:.2}")
    } else {
        format!("{v:.3}")
    }
}

// Draw the first, last and both extrema in each contiguous screen-pixel
// column, in source order. Hover and the table still use every input sample.
#[derive(Default)]
struct PixelColumn {
    x: Option<i64>,
    first: (usize, egui::Pos2),
    last: (usize, egui::Pos2),
    low: (usize, egui::Pos2),
    high: (usize, egui::Pos2),
}
impl PixelColumn {
    fn push(&mut self, index: usize, point: egui::Pos2, x: i64, line: &mut Vec<egui::Pos2>) {
        let sample = (index, point);
        if self.x != Some(x) {
            self.flush(line);
            self.x = Some(x);
            self.first = sample;
            self.low = sample;
            self.high = sample;
        }
        self.last = sample;
        if point.y < self.low.1.y {
            self.low = sample;
        }
        if point.y > self.high.1.y {
            self.high = sample;
        }
    }
    fn flush(&mut self, line: &mut Vec<egui::Pos2>) {
        if self.x.take().is_none() {
            return;
        }
        let mut samples = [self.first, self.low, self.high, self.last];
        samples.sort_unstable_by_key(|sample| sample.0);
        let mut previous = None;
        for (index, point) in samples {
            if previous != Some(index) {
                line.push(point);
            }
            previous = Some(index);
        }
    }
}
