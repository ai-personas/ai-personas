//! Markdown and Jupyter Notebook structural delta engines.

use super::code::{diff_lines_structured, extract_symbol_from_line};
use super::structured::compute_json_result;
use super::super::{
    DefaultInspectMode, DeltaResult, DeltaVisual, DocumentDeltaData, SectionChangeKind,
    SectionChangeMarker,
};
use super::{
    binary_summary_result, decode_text, finish_result, format_line_delta_badge,
    make_preview_payload, media_base_lc, plural, truncate_str, DeltaComputeContext, DeltaEngine,
    CHIP_ADD, CHIP_DEL, CHIP_INFO, CHIP_MOD,
};
use crate::desktop::renderers::probe::FileProbe;
use pulldown_cmark::{Event, HeadingLevel, Options as MdOptions, Parser as MdParser, Tag, TagEnd};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

const CAP_DOCUMENT: u64 = 6 * 1024 * 1024;
const CAP_NOTEBOOK: u64 = 8 * 1024 * 1024;

pub struct MarkdownDeltaEngine;
pub struct NotebookDeltaEngine;

impl DeltaEngine for MarkdownDeltaEngine {
    fn id(&self) -> &'static str {
        "delta.markdown"
    }

    fn score(&self, probe: &FileProbe) -> Option<i16> {
        if probe.format_id == "ipynb" || probe.ext == "ipynb" {
            return None;
        }
        let mime = media_base_lc(&probe.declared_mime);
        if matches!(probe.format_id.as_str(), "md" | "readme")
            || matches!(
                probe.ext.as_str(),
                "md" | "markdown" | "mdown" | "mkd" | "mkdn" | "mdx"
            )
            || matches!(mime.as_str(), "text/markdown" | "text/x-markdown")
        {
            Some(94)
        } else {
            None
        }
    }

    fn max_bytes(&self, _probe: &FileProbe) -> u64 {
        CAP_DOCUMENT
    }

    fn compute(&self, ctx: &DeltaComputeContext<'_>) -> DeltaResult {
        compute_markdown_result(ctx)
    }
}

impl DeltaEngine for NotebookDeltaEngine {
    fn id(&self) -> &'static str {
        "delta.notebook"
    }

    fn score(&self, probe: &FileProbe) -> Option<i16> {
        let mime = media_base_lc(&probe.declared_mime);
        if probe.format_id == "ipynb"
            || probe.ext == "ipynb"
            || mime == "application/x-ipynb+json"
        {
            Some(94)
        } else {
            None
        }
    }

    fn max_bytes(&self, _probe: &FileProbe) -> u64 {
        CAP_NOTEBOOK
    }

    fn compute(&self, ctx: &DeltaComputeContext<'_>) -> DeltaResult {
        compute_notebook_result(ctx)
    }
}

struct MarkdownSection {
    ordinal: usize,
    unique_title: String,
    body: String,
}

fn markdown_parser_options() -> MdOptions {
    MdOptions::ENABLE_TABLES
        | MdOptions::ENABLE_STRIKETHROUGH
        | MdOptions::ENABLE_TASKLISTS
        | MdOptions::ENABLE_FOOTNOTES
        | MdOptions::ENABLE_MATH
        | MdOptions::ENABLE_GFM
        | MdOptions::ENABLE_YAML_STYLE_METADATA_BLOCKS
}

/// Extract H1..H3 Markdown sections with 0-based heading ordinals matching
/// `crate::desktop::document::markdown_headings` and `render_markdown_inner` 1-for-1.
fn extract_markdown_sections_indexed(text: &str) -> Vec<MarkdownSection> {
    let mut sections: Vec<MarkdownSection> = Vec::new();
    let mut seen_counts: HashMap<String, usize> = HashMap::new();
    let mut h13_ordinal: usize = 0;
    let mut active_heading: Option<(usize, String)> = None;
    let mut current_section: Option<(usize, String, usize)> = None;

    for (event, range) in MdParser::new_ext(text, markdown_parser_options()).into_offset_iter() {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                if matches!(
                    level,
                    HeadingLevel::H1 | HeadingLevel::H2 | HeadingLevel::H3
                ) {
                    if let Some((prev_ord, prev_title, body_start)) = current_section.take() {
                        let start = body_start.min(text.len());
                        let end = range.start.min(text.len()).max(start);
                        let body = text.get(start..end).unwrap_or("").to_owned();
                        sections.push(MarkdownSection {
                            ordinal: prev_ord,
                            unique_title: prev_title,
                            body,
                        });
                    }
                    let ord = h13_ordinal;
                    h13_ordinal += 1;
                    active_heading = Some((ord, String::new()));
                }
            }
            Event::End(TagEnd::Heading(_)) => {
                if let Some((ord, raw_title)) = active_heading.take() {
                    let collapsed = raw_title.split_whitespace().collect::<Vec<_>>().join(" ");
                    if !collapsed.is_empty() {
                        let display = truncate_str(&collapsed, 64);
                        let count = seen_counts.entry(display.clone()).or_insert(0);
                        *count += 1;
                        let unique_title = if *count == 1 {
                            display
                        } else {
                            format!("{display} ({count})")
                        };
                        current_section = Some((ord, unique_title, range.end));
                    }
                }
            }
            Event::Text(t) | Event::Code(t) | Event::InlineMath(t) => {
                if let Some((_, buf)) = &mut active_heading {
                    buf.push_str(t.as_ref());
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if let Some((_, buf)) = &mut active_heading {
                    buf.push(' ');
                }
            }
            _ => {}
        }
    }

    if let Some((ord, unique_title, body_start)) = current_section {
        let start = body_start.min(text.len());
        let body = text.get(start..).unwrap_or("").to_owned();
        sections.push(MarkdownSection {
            ordinal: ord,
            unique_title,
            body,
        });
    }

    sections
}

fn parse_md_heading(trimmed: &str) -> Option<String> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=3).contains(&hashes) {
        return None;
    }
    let rest = trimmed[hashes..].strip_prefix(' ')?;
    let cleaned = rest.trim().trim_end_matches('#').trim();
    if cleaned.is_empty() {
        None
    } else {
        Some(truncate_str(cleaned, 64))
    }
}

fn compute_markdown_result(ctx: &DeltaComputeContext<'_>) -> DeltaResult {
    let key = ctx.key;
    let prev_bytes = ctx.prev_bytes.as_deref();
    let curr_bytes = &ctx.curr_bytes;
    let Some(curr_text) = decode_text(curr_bytes) else {
        return binary_summary_result(key, ctx.prev_len, ctx.curr_len, None);
    };
    let prev_text = prev_bytes.and_then(decode_text).unwrap_or_default();

    let prev_sections = if prev_text.is_empty() {
        Vec::new()
    } else {
        extract_markdown_sections_indexed(&prev_text)
    };
    let curr_sections = extract_markdown_sections_indexed(&curr_text);

    let prev_map: HashMap<&str, &str> = prev_sections
        .iter()
        .map(|s| (s.unique_title.as_str(), s.body.trim()))
        .collect();
    let curr_set: HashSet<&str> = curr_sections
        .iter()
        .map(|s| s.unique_title.as_str())
        .collect();

    let mut added_sections = Vec::new();
    let mut modified_sections = Vec::new();
    let mut removed_sections = Vec::new();
    let mut section_markers = Vec::new();

    for sec in &curr_sections {
        match prev_map.get(sec.unique_title.as_str()) {
            None => {
                added_sections.push(sec.unique_title.clone());
                section_markers.push(SectionChangeMarker {
                    ordinal: sec.ordinal,
                    title: sec.unique_title.clone(),
                    kind: SectionChangeKind::Added,
                });
            }
            Some(&prev_body) if prev_body != sec.body.trim() => {
                modified_sections.push(sec.unique_title.clone());
                section_markers.push(SectionChangeMarker {
                    ordinal: sec.ordinal,
                    title: sec.unique_title.clone(),
                    kind: SectionChangeKind::Modified,
                });
            }
            _ => {}
        }
    }
    for sec in &prev_sections {
        if !curr_set.contains(sec.unique_title.as_str()) {
            removed_sections.push(sec.unique_title.clone());
        }
    }

    let diff = diff_lines_structured(&prev_text, &curr_text);

    let mut headline_parts = Vec::new();
    for s in modified_sections.iter().take(2) {
        headline_parts.push(format!("~{s}"));
    }
    for s in added_sections.iter().take(2) {
        if headline_parts.len() < 3 {
            headline_parts.push(format!("+{s}"));
        }
    }
    for s in removed_sections.iter().take(1) {
        if headline_parts.len() < 3 {
            headline_parts.push(format!("\u{2212}{s}"));
        }
    }
    let line_part = format_line_delta_badge(diff.added_lines, diff.removed_lines);
    if !line_part.is_empty() {
        headline_parts.push(line_part);
    }
    let headline = if headline_parts.is_empty() {
        "Markdown updated".to_owned()
    } else {
        headline_parts.join(" \u{00b7} ")
    };

    let mut chips = Vec::new();
    if diff.added_lines > 0 {
        chips.push((format!("+{}", diff.added_lines), CHIP_ADD));
    }
    if diff.removed_lines > 0 {
        chips.push((format!("\u{2212}{}", diff.removed_lines), CHIP_DEL));
    }
    let sec_changes = added_sections.len() + removed_sections.len() + modified_sections.len();
    if sec_changes > 0 {
        chips.push((
            format!("{sec_changes} {}", plural(sec_changes, "section", "sections")),
            CHIP_INFO,
        ));
    }
    if chips.is_empty() {
        chips.push(("Markdown".to_owned(), CHIP_INFO));
    }

    finish_result(
        key.clone(),
        headline,
        chips,
        DeltaVisual::Document(DocumentDeltaData {
            format_label: "Markdown".to_owned(),
            added_sections,
            removed_sections,
            modified_sections,
            section_markers,
            added_lines: diff.added_lines,
            removed_lines: diff.removed_lines,
            hunks: diff.hunks,
            truncated: diff.truncated,
            preview: make_preview_payload(
                ctx,
                DefaultInspectMode::PreviewFirst,
                Some("builtin.markdown"),
                None,
            ),
        }),
    )
}

struct StreamFnv1a64(u64);

impl StreamFnv1a64 {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    #[inline]
    fn write_byte(&mut self, b: u8) {
        self.0 ^= u64::from(b);
        self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
    }

    #[inline]
    fn write_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_byte(b);
        }
    }

    #[inline]
    fn write_usize(&mut self, n: usize) {
        self.write_bytes(&(n as u64).to_le_bytes());
    }

    fn write_value_slice(&mut self, slice: &[Value]) {
        enum Frame<'a> {
            Val(&'a Value),
            Key(&'a str),
            End(u8),
        }
        self.write_byte(b'[');
        self.write_usize(slice.len());
        let mut stack: Vec<Frame<'_>> = Vec::with_capacity(slice.len().min(64));
        for v in slice.iter().rev() {
            stack.push(Frame::Val(v));
        }
        while let Some(frame) = stack.pop() {
            match frame {
                Frame::End(tag) => self.write_byte(tag),
                Frame::Key(k) => {
                    self.write_byte(b'K');
                    self.write_usize(k.len());
                    self.write_bytes(k.as_bytes());
                }
                Frame::Val(v) => match v {
                    Value::Null => self.write_byte(b'N'),
                    Value::Bool(b) => {
                        self.write_byte(if *b { b'T' } else { b'F' });
                    }
                    Value::Number(n) => {
                        self.write_byte(b'D');
                        if let Some(i) = n.as_i64() {
                            self.write_byte(b'i');
                            self.write_bytes(&i.to_le_bytes());
                        } else if let Some(u) = n.as_u64() {
                            self.write_byte(b'u');
                            self.write_bytes(&u.to_le_bytes());
                        } else if let Some(f) = n.as_f64() {
                            self.write_byte(b'f');
                            self.write_bytes(&f.to_bits().to_le_bytes());
                        } else {
                            let s = n.to_string();
                            self.write_usize(s.len());
                            self.write_bytes(s.as_bytes());
                        }
                    }
                    Value::String(s) => {
                        self.write_byte(b'S');
                        self.write_usize(s.len());
                        self.write_bytes(s.as_bytes());
                    }
                    Value::Array(arr) => {
                        self.write_byte(b'[');
                        self.write_usize(arr.len());
                        stack.push(Frame::End(b']'));
                        for item in arr.iter().rev() {
                            stack.push(Frame::Val(item));
                        }
                    }
                    Value::Object(map) => {
                        self.write_byte(b'{');
                        self.write_usize(map.len());
                        stack.push(Frame::End(b'}'));
                        for (k, val) in map.iter().rev() {
                            stack.push(Frame::Val(val));
                            stack.push(Frame::Key(k.as_str()));
                        }
                    }
                },
            }
        }
        self.write_byte(b']');
    }

    fn finish(self) -> u64 {
        self.0
    }
}

fn hash_json_value_slice(slice: &[Value]) -> u64 {
    let mut h = StreamFnv1a64::new();
    h.write_value_slice(slice);
    h.finish()
}

struct NotebookCellInfo {
    id: Option<String>,
    cell_type: String,
    label: String,
    source: String,
    outputs_hash: u64,
    outputs_count: usize,
}

fn parse_notebook_cells(bytes: &[u8]) -> Result<Vec<NotebookCellInfo>, String> {
    let root: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let cells = root
        .get("cells")
        .and_then(Value::as_array)
        .ok_or_else(|| "Missing notebook cells array".to_owned())?;

    let mut out = Vec::with_capacity(cells.len());
    for (idx, cell) in cells.iter().enumerate() {
        let cell_type = cell
            .get("cell_type")
            .and_then(Value::as_str)
            .unwrap_or("code")
            .to_owned();
        let id = cell
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let source = match cell.get("source") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(lines)) => {
                let mut buf = String::new();
                for l in lines {
                    if let Some(s) = l.as_str() {
                        buf.push_str(s);
                    }
                }
                buf
            }
            _ => String::new(),
        };
        let outputs_arr = cell.get("outputs").and_then(Value::as_array);
        let outputs_count = outputs_arr.map(Vec::len).unwrap_or(0);
        let outputs_hash = outputs_arr.map(|a| hash_json_value_slice(a)).unwrap_or(0);

        let first_line = source
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("");
        let label_text = if cell_type == "markdown" {
            parse_md_heading(first_line).unwrap_or_else(|| {
                if first_line.is_empty() {
                    format!("Markdown #{}", idx + 1)
                } else {
                    truncate_str(first_line, 44)
                }
            })
        } else if let Some(sym) = extract_symbol_from_line(first_line) {
            sym
        } else if !first_line.is_empty() {
            truncate_str(first_line, 44)
        } else {
            format!("Cell #{}", idx + 1)
        };
        let tag = match cell_type.as_str() {
            "markdown" => "md",
            "raw" => "raw",
            _ => "code",
        };
        out.push(NotebookCellInfo {
            id,
            cell_type,
            label: format!("[{tag}] {label_text}"),
            source,
            outputs_hash,
            outputs_count,
        });
    }
    Ok(out)
}

fn flatten_notebook_sources(cells: &[NotebookCellInfo]) -> String {
    let mut buf = String::new();
    for (idx, cell) in cells.iter().enumerate() {
        buf.push_str(&format!("# %% [{}] Cell {}\n", cell.cell_type, idx + 1));
        buf.push_str(&cell.source);
        if !cell.source.ends_with('\n') {
            buf.push('\n');
        }
    }
    buf
}

fn compute_notebook_result(ctx: &DeltaComputeContext<'_>) -> DeltaResult {
    let key = ctx.key;
    let prev_bytes = ctx.prev_bytes.as_deref();
    let curr_bytes = &ctx.curr_bytes;
    let curr_cells = match parse_notebook_cells(curr_bytes) {
        Ok(c) => c,
        Err(_) => return compute_json_result(ctx),
    };
    let prev_cells = match prev_bytes {
        Some(bytes) => parse_notebook_cells(bytes).unwrap_or_default(),
        None => Vec::new(),
    };

    let mut added_sections = Vec::new();
    let mut removed_sections = Vec::new();
    let mut modified_sections = Vec::new();
    let mut section_markers = Vec::new();
    let mut output_changes = 0usize;
    let mut added_code = 0usize;
    let mut added_md = 0usize;

    let use_ids = !prev_cells.is_empty()
        && prev_cells.iter().all(|c| c.id.is_some())
        && curr_cells.iter().all(|c| c.id.is_some());

    if use_ids {
        let prev_by_id: HashMap<&str, &NotebookCellInfo> = prev_cells
            .iter()
            .filter_map(|c| c.id.as_deref().map(|id| (id, c)))
            .collect();
        let curr_ids: HashSet<&str> = curr_cells
            .iter()
            .filter_map(|c| c.id.as_deref())
            .collect();

        for (idx, cell) in curr_cells.iter().enumerate() {
            let id = cell.id.as_deref().unwrap_or("");
            match prev_by_id.get(id) {
                None => {
                    if cell.cell_type == "code" {
                        added_code += 1;
                    } else if cell.cell_type == "markdown" {
                        added_md += 1;
                    }
                    added_sections.push(cell.label.clone());
                    section_markers.push(SectionChangeMarker {
                        ordinal: idx,
                        title: cell.label.clone(),
                        kind: SectionChangeKind::Added,
                    });
                }
                Some(prev_cell) => {
                    let src_changed = prev_cell.source != cell.source;
                    let out_changed = prev_cell.outputs_hash != cell.outputs_hash
                        || prev_cell.outputs_count != cell.outputs_count;
                    if out_changed {
                        output_changes += 1;
                    }
                    if src_changed || out_changed {
                        let label = if src_changed && out_changed {
                            format!("{} (+output)", cell.label)
                        } else if src_changed {
                            cell.label.clone()
                        } else {
                            format!("{} (output)", cell.label)
                        };
                        modified_sections.push(label.clone());
                        section_markers.push(SectionChangeMarker {
                            ordinal: idx,
                            title: label,
                            kind: SectionChangeKind::Modified,
                        });
                    }
                }
            }
        }
        for cell in &prev_cells {
            let id = cell.id.as_deref().unwrap_or("");
            if !curr_ids.contains(id) {
                removed_sections.push(cell.label.clone());
            }
        }
    } else {
        let shared = prev_cells.len().min(curr_cells.len());
        for i in 0..shared {
            let p = &prev_cells[i];
            let c = &curr_cells[i];
            let src_changed = p.source != c.source || p.cell_type != c.cell_type;
            let out_changed =
                p.outputs_hash != c.outputs_hash || p.outputs_count != c.outputs_count;
            if out_changed {
                output_changes += 1;
            }
            if src_changed || out_changed {
                let label = if src_changed && out_changed {
                    format!("{} (+output)", c.label)
                } else if src_changed {
                    c.label.clone()
                } else {
                    format!("{} (output)", c.label)
                };
                modified_sections.push(label.clone());
                section_markers.push(SectionChangeMarker {
                    ordinal: i,
                    title: label,
                    kind: SectionChangeKind::Modified,
                });
            }
        }
        for (idx, cell) in curr_cells.iter().enumerate().skip(shared) {
            if cell.cell_type == "code" {
                added_code += 1;
            } else if cell.cell_type == "markdown" {
                added_md += 1;
            }
            added_sections.push(cell.label.clone());
            section_markers.push(SectionChangeMarker {
                ordinal: idx,
                title: cell.label.clone(),
                kind: SectionChangeKind::Added,
            });
        }
        for cell in prev_cells.iter().skip(shared) {
            removed_sections.push(cell.label.clone());
        }
    }

    let prev_flat = flatten_notebook_sources(&prev_cells);
    let curr_flat = flatten_notebook_sources(&curr_cells);
    let diff = diff_lines_structured(&prev_flat, &curr_flat);

    let mut parts = Vec::new();
    let mut chips = Vec::new();
    if prev_cells.is_empty() {
        parts.push(format!(
            "New notebook \u{00b7} {} {}",
            curr_cells.len(),
            plural(curr_cells.len(), "cell", "cells")
        ));
        if added_code > 0 {
            chips.push((format!("{added_code} code"), CHIP_ADD));
        }
        if added_md > 0 {
            chips.push((format!("{added_md} md"), CHIP_INFO));
        }
    } else {
        if !added_sections.is_empty() {
            let s = format!(
                "+{} {}",
                added_sections.len(),
                plural(added_sections.len(), "cell", "cells")
            );
            parts.push(s.clone());
            chips.push((s, CHIP_ADD));
        }
        if !modified_sections.is_empty() {
            let s = format!("~{} modified", modified_sections.len());
            parts.push(s.clone());
            chips.push((s, CHIP_MOD));
        }
        if !removed_sections.is_empty() {
            let s = format!(
                "\u{2212}{} {}",
                removed_sections.len(),
                plural(removed_sections.len(), "cell", "cells")
            );
            parts.push(s.clone());
            chips.push((s, CHIP_DEL));
        }
        if output_changes > 0 {
            let s = format!(
                "{output_changes} {} updated",
                plural(output_changes, "output", "outputs")
            );
            parts.push(s);
            chips.push((format!("{output_changes} outputs"), CHIP_INFO));
        }
    }

    if chips.is_empty() {
        chips.push(("Notebook".to_owned(), CHIP_INFO));
    }
    let headline = if parts.is_empty() {
        "Notebook metadata updated".to_owned()
    } else {
        parts.join(" \u{00b7} ")
    };

    finish_result(
        key.clone(),
        headline,
        chips,
        DeltaVisual::Document(DocumentDeltaData {
            format_label: "Notebook".to_owned(),
            added_sections,
            removed_sections,
            modified_sections,
            section_markers,
            added_lines: diff.added_lines,
            removed_lines: diff.removed_lines,
            hunks: diff.hunks,
            truncated: diff.truncated,
            preview: make_preview_payload(
                ctx,
                DefaultInspectMode::PreviewFirst,
                Some("builtin.notebook"),
                None,
            ),
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_json_value_slice_is_deterministic_and_sensitive() {
        let a = vec![serde_json::json!({"text": ["hello\n"], "count": 1})];
        let b = vec![serde_json::json!({"text": ["hello\n"], "count": 1})];
        let c = vec![serde_json::json!({"text": ["hello\n"], "count": 2})];
        let d = vec![serde_json::json!({"text": ["hello\n"], "count": "1"})];
        assert_eq!(hash_json_value_slice(&a), hash_json_value_slice(&b));
        assert_ne!(hash_json_value_slice(&a), hash_json_value_slice(&c));
        assert_ne!(hash_json_value_slice(&a), hash_json_value_slice(&d));
    }
}
