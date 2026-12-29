//! Jupyter Notebook data model, JSON parser, embedded image decoder, and ANSI SGR
//! stream/traceback styling.

use super::MAX_CELLS;
use crate::desktop::renderers::search_kit::find_matches_ci;
use crate::desktop::{html_view, theme};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use eframe::egui::{self, Color32, FontId};
use serde_json::Value;
use std::io::Cursor;

const MAX_IMAGE_BYTES: usize = 16 * 1024 * 1024;
const MAX_SVG_BYTES: usize = 8 * 1024 * 1024;
const MAX_IMAGE_PIXELS: u64 = 32 * 1024 * 1024;
const MAX_IMAGE_SIDE: u32 = 1600;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CellKind {
    Markdown,
    Code,
    Raw,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StreamKind {
    Stdout,
    Stderr,
}

pub(super) enum NotebookImageCandidate {
    Svg(String),
    Raster {
        b64: String,
        format: image::ImageFormat,
        label: &'static str,
    },
}

pub(super) struct NotebookImage {
    pub(super) format_label: &'static str,
    pub(super) orig_w: u32,
    pub(super) orig_h: u32,
    pub(super) needs_paper_backing: bool,
    candidates: Vec<NotebookImageCandidate>,
    pub(super) error: Option<String>,
}

impl NotebookImage {
    /// Lazily decode the first valid image candidate into RGBA pixels for GPU upload.
    pub(super) fn decode_pixels(&mut self) -> Option<egui::ColorImage> {
        if self.error.is_some() || self.candidates.is_empty() {
            return None;
        }
        let mut first_err: Option<(String, &'static str)> = None;
        for cand in &self.candidates {
            match cand {
                NotebookImageCandidate::Svg(raw) => match decode_svg_image_pixels(raw) {
                    Ok((w, h, pixels)) => {
                        self.format_label = "SVG";
                        self.orig_w = w;
                        self.orig_h = h;
                        self.needs_paper_backing = true;
                        self.error = None;
                        return Some(pixels);
                    }
                    Err(err) => {
                        if first_err.is_none() {
                            first_err = Some((err, "SVG"));
                        }
                    }
                },
                NotebookImageCandidate::Raster { b64, format, label } => {
                    match decode_raster_image_pixels(b64, *format) {
                        Ok((w, h, has_transparency, pixels)) => {
                            self.format_label = label;
                            self.orig_w = w;
                            self.orig_h = h;
                            self.needs_paper_backing = has_transparency;
                            self.error = None;
                            return Some(pixels);
                        }
                        Err(err) => {
                            if first_err.is_none() {
                                first_err = Some((err, label));
                            }
                        }
                    }
                }
            }
        }
        if let Some((err, label)) = first_err {
            self.format_label = label;
            self.error = Some(err);
        }
        self.candidates.clear();
        None
    }
}

pub(super) struct NotebookAttachment {
    pub(super) name: String,
    pub(super) image: NotebookImage,
}

pub(super) struct AttachmentRef {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) alt: String,
    pub(super) attachment_idx: usize,
}

pub(super) struct HtmlOutput {
    pub(super) fragment: html_view::PassiveFragment,
    pub(super) plain_text: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum AnsiColor {
    #[default]
    Default,
    Black,
    Red,
    Green,
    Yellow,
    Blue,
    Magenta,
    Cyan,
    White,
    BrightBlack,
    BrightRed,
    BrightGreen,
    BrightYellow,
    BrightBlue,
    BrightMagenta,
    BrightCyan,
    BrightWhite,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct AnsiStyle {
    fg: AnsiColor,
    bold: bool,
    dim: bool,
}

#[derive(Clone, Debug)]
pub(super) struct AnsiSpan {
    text: String,
    style: AnsiStyle,
}

pub(super) struct DisplayOutput {
    pub(super) execution_count: Option<i64>,
    pub(super) images: Vec<NotebookImage>,
    pub(super) markdown: Option<String>,
    pub(super) latex: Option<String>,
    pub(super) latex_unicode: Option<String>,
    pub(super) html: Option<HtmlOutput>,
    pub(super) json: Option<String>,
    pub(super) plain: Option<String>,
    pub(super) styled_plain: Vec<Vec<AnsiSpan>>,
}

pub(super) enum CellOutput {
    Stream {
        kind: StreamKind,
        text: String,
        styled_lines: Vec<Vec<AnsiSpan>>,
    },
    Error {
        ename: String,
        evalue: String,
        traceback: Vec<String>,
        plain_traceback: String,
        styled_traceback: Vec<Vec<AnsiSpan>>,
    },
    Display(Box<DisplayOutput>),
}

impl CellOutput {
    pub(super) fn is_error(&self) -> bool {
        matches!(self, Self::Error { .. })
    }

    pub(super) fn matches_query(&self, q_lower: &str) -> bool {
        match self {
            Self::Stream { text, .. } => text.to_lowercase().contains(q_lower),
            Self::Error {
                ename,
                evalue,
                traceback,
                ..
            } => {
                ename.to_lowercase().contains(q_lower)
                    || evalue.to_lowercase().contains(q_lower)
                    || traceback.iter().any(|l| l.to_lowercase().contains(q_lower))
            }
            Self::Display(d) => {
                d.markdown
                    .as_deref()
                    .is_some_and(|m| m.to_lowercase().contains(q_lower))
                    || d.latex
                        .as_deref()
                        .is_some_and(|l| l.to_lowercase().contains(q_lower))
                    || d.latex_unicode
                        .as_deref()
                        .is_some_and(|l| l.to_lowercase().contains(q_lower))
                    || d.html
                        .as_ref()
                        .is_some_and(|h| h.fragment.count_matches(q_lower) > 0)
                    || d.json
                        .as_deref()
                        .is_some_and(|j| j.to_lowercase().contains(q_lower))
                    || d.plain
                        .as_deref()
                        .is_some_and(|t| t.to_lowercase().contains(q_lower))
            }
        }
    }
}

pub(super) struct NotebookCell {
    pub(super) index: usize,
    pub(super) kind: CellKind,
    pub(super) execution_count: Option<i64>,
    pub(super) source: String,
    pub(super) line_count: usize,
    pub(super) language_override: Option<String>,
    pub(super) attachments: Vec<NotebookAttachment>,
    pub(super) attachment_refs: Vec<AttachmentRef>,
    pub(super) outputs: Vec<CellOutput>,
}

impl NotebookCell {
    pub(super) fn has_error(&self) -> bool {
        self.outputs.iter().any(CellOutput::is_error)
    }

    pub(super) fn matches_query(&self, q_lower: &str) -> bool {
        if q_lower.is_empty() {
            return true;
        }
        self.source.to_lowercase().contains(q_lower)
            || self.outputs.iter().any(|o| o.matches_query(q_lower))
    }
}

pub(super) struct ParsedNotebook {
    pub(super) nbformat: String,
    pub(super) kernel_name: String,
    pub(super) language: String,
    pub(super) language_version: Option<String>,
    pub(super) cells: Vec<NotebookCell>,
    pub(super) truncated_cells: usize,
    pub(super) markdown_count: usize,
    pub(super) code_count: usize,
    pub(super) raw_count: usize,
    pub(super) with_outputs_count: usize,
}

impl ParsedNotebook {
    pub(super) fn parse(source: &str) -> Result<Self, String> {
        let root: Value = serde_json::from_str(source.strip_prefix('\u{feff}').unwrap_or(source))
            .map_err(|e| format!("Invalid notebook JSON: {e}"))?;
        let obj = root
            .as_object()
            .ok_or_else(|| "Notebook root must be a JSON object.".to_owned())?;
        let nb_major = obj
            .get("nbformat")
            .and_then(Value::as_u64)
            .ok_or_else(|| {
                "JSON document does not declare a numeric `nbformat` field.".to_owned()
            })?;
        let nb_minor = obj
            .get("nbformat_minor")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let nbformat = format!("{nb_major}.{nb_minor}");

        // Support standard nbformat v4 `cells` as well as legacy v3 `worksheets[*].cells`.
        let raw_cells: Vec<&Value> = if let Some(arr) = obj.get("cells").and_then(Value::as_array) {
            arr.iter().collect()
        } else if let Some(sheets) = obj.get("worksheets").and_then(Value::as_array) {
            sheets
                .iter()
                .filter_map(|s| s.get("cells").and_then(Value::as_array))
                .flat_map(|c| c.iter())
                .collect()
        } else {
            return Err("Notebook JSON does not contain a `cells` array.".into());
        };

        let meta = obj.get("metadata").and_then(Value::as_object);
        let kernelspec = meta
            .and_then(|m| m.get("kernelspec"))
            .and_then(Value::as_object);
        let lang_info = meta
            .and_then(|m| m.get("language_info"))
            .and_then(Value::as_object);

        let kernel_name = kernelspec
            .and_then(|k| k.get("display_name").and_then(Value::as_str))
            .or_else(|| kernelspec.and_then(|k| k.get("name").and_then(Value::as_str)))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Kernel unspecified")
            .to_owned();

        let language = lang_info
            .and_then(|l| l.get("name").and_then(Value::as_str))
            .or_else(|| kernelspec.and_then(|k| k.get("language").and_then(Value::as_str)))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                if kernel_name.to_ascii_lowercase().contains("python") {
                    "python".to_owned()
                } else {
                    "text".to_owned()
                }
            });

        let language_version = lang_info
            .and_then(|l| l.get("version").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let total_raw = raw_cells.len();
        let truncated_cells = total_raw.saturating_sub(MAX_CELLS);
        let mut cells = Vec::with_capacity(total_raw.min(MAX_CELLS));
        let mut markdown_count = 0_usize;
        let mut code_count = 0_usize;
        let mut raw_count = 0_usize;
        let mut with_outputs_count = 0_usize;

        for (idx, cell_val) in raw_cells.into_iter().take(MAX_CELLS).enumerate() {
            let Some(cell_obj) = cell_val.as_object() else {
                continue;
            };
            let cell_type = cell_obj
                .get("cell_type")
                .and_then(Value::as_str)
                .unwrap_or("raw");
            let mut source = cell_obj
                .get("source")
                .or_else(|| cell_obj.get("input"))
                .map(join_nb_strings)
                .unwrap_or_default();
            let kind = match cell_type {
                "markdown" => {
                    markdown_count += 1;
                    CellKind::Markdown
                }
                "heading" => {
                    // Legacy nbformat v3 heading cells map cleanly to Markdown headings.
                    let level = cell_obj
                        .get("level")
                        .and_then(Value::as_u64)
                        .unwrap_or(1)
                        .clamp(1, 6) as usize;
                    source = format!("{} {}", "#".repeat(level), source.trim());
                    markdown_count += 1;
                    CellKind::Markdown
                }
                "code" => {
                    code_count += 1;
                    CellKind::Code
                }
                _ => {
                    raw_count += 1;
                    CellKind::Raw
                }
            };
            let execution_count = if kind == CellKind::Code {
                cell_obj
                    .get("execution_count")
                    .or_else(|| cell_obj.get("prompt_number"))
                    .and_then(Value::as_i64)
            } else {
                None
            };
            let line_count = source
                .strip_suffix('\n')
                .unwrap_or(&source)
                .split('\n')
                .count()
                .max(1);
            let language_override = if kind == CellKind::Code {
                detect_cell_language_override(cell_obj, &source, &language)
            } else {
                None
            };
            let attachments = if kind == CellKind::Markdown {
                parse_cell_attachments(cell_obj.get("attachments"))
            } else {
                Vec::new()
            };
            let attachment_refs = if kind == CellKind::Markdown && !attachments.is_empty() {
                find_attachment_refs(&source, &attachments)
            } else {
                Vec::new()
            };
            let outputs = if kind == CellKind::Code {
                parse_cell_outputs(cell_obj.get("outputs"))
            } else {
                Vec::new()
            };
            if !outputs.is_empty() {
                with_outputs_count += 1;
            }
            cells.push(NotebookCell {
                index: idx + 1,
                kind,
                execution_count,
                source,
                line_count,
                language_override,
                attachments,
                attachment_refs,
                outputs,
            });
        }

        Ok(Self {
            nbformat,
            kernel_name,
            language,
            language_version,
            cells,
            truncated_cells,
            markdown_count,
            code_count,
            raw_count,
            with_outputs_count,
        })
    }

    pub(super) fn all_code_source(&self) -> String {
        let mut out = String::new();
        for cell in &self.cells {
            if cell.kind == CellKind::Code && !cell.source.trim().is_empty() {
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                if let Some(n) = cell.execution_count {
                    out.push_str(&format!("# In[{n}]:\n"));
                } else {
                    out.push_str(&format!("# Cell {}:\n", cell.index));
                }
                out.push_str(&cell.source);
            }
        }
        out
    }
}

fn normalize_lang_key(lang: &str) -> &str {
    match lang.trim() {
        s if s.eq_ignore_ascii_case("python3") || s.eq_ignore_ascii_case("py") => "python",
        s if s.eq_ignore_ascii_case("js") => "javascript",
        s if s.eq_ignore_ascii_case("ts") => "typescript",
        s if s.eq_ignore_ascii_case("md") => "markdown",
        s if s.eq_ignore_ascii_case("sh") || s.eq_ignore_ascii_case("shell") => "bash",
        s => s,
    }
}

fn detect_cell_language_override(
    cell_obj: &serde_json::Map<String, Value>,
    source: &str,
    notebook_lang: &str,
) -> Option<String> {
    let meta = cell_obj.get("metadata").and_then(Value::as_object);
    let meta_lang = meta
        .and_then(|m| {
            m.get("language")
                .and_then(Value::as_str)
                .or_else(|| {
                    m.get("vscode")
                        .and_then(Value::as_object)
                        .and_then(|v| v.get("languageId").and_then(Value::as_str))
                })
        })
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let candidate: Option<&str> = meta_lang.or_else(|| {
        let first = source.lines().find(|l| !l.trim().is_empty())?.trim();
        let rest = first.strip_prefix("%%")?;
        let magic = rest
            .split(|c: char| c.is_ascii_whitespace() || c == ';')
            .next()?
            .trim();
        match magic.to_ascii_lowercase().as_str() {
            "bash" | "sh" | "script" => Some("bash"),
            "sql" => Some("sql"),
            "html" => Some("html"),
            "javascript" | "js" => Some("javascript"),
            "latex" => Some("latex"),
            "ruby" => Some("ruby"),
            "perl" => Some("perl"),
            "r" => Some("r"),
            "julia" => Some("julia"),
            "rust" => Some("rust"),
            "cython" => Some("cython"),
            "c" => Some("c"),
            "cpp" | "c++" => Some("cpp"),
            "markdown" | "md" => Some("markdown"),
            "python" | "python3" => Some("python"),
            _ => None,
        }
    });

    let cand = candidate?;
    let norm_cand = normalize_lang_key(cand);
    let norm_nb = normalize_lang_key(notebook_lang);
    if norm_cand.eq_ignore_ascii_case(norm_nb) {
        None
    } else {
        Some(norm_cand.to_ascii_lowercase())
    }
}

fn find_ascii_ci(haystack: &str, needle_lower: &str) -> Option<usize> {
    let hb = haystack.as_bytes();
    let nb = needle_lower.as_bytes();
    if nb.is_empty() || nb.len() > hb.len() {
        return None;
    }
    let first = nb[0];
    let end = hb.len() - nb.len();
    for i in 0..=end {
        if hb[i].to_ascii_lowercase() == first && hb[i..i + nb.len()].eq_ignore_ascii_case(nb) {
            return Some(i);
        }
    }
    None
}

fn extract_attachment_name(raw_target: &str) -> Option<&str> {
    let trimmed = raw_target.trim();
    let inner = if let Some(rest) = trimmed.strip_prefix('<') {
        rest.split_once('>').map(|(a, _)| a).unwrap_or(rest)
    } else {
        let without_title = if let Some(idx) = trimmed.find(" \"") {
            &trimmed[..idx]
        } else if let Some(idx) = trimmed.find(" '") {
            &trimmed[..idx]
        } else {
            trimmed
        };
        without_title.trim()
    };
    if inner
        .as_bytes()
        .get(..11)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"attachment:"))
    {
        let name = inner[11..].trim();
        if !name.is_empty() {
            return Some(name);
        }
    }
    None
}

fn parse_html_attr<'a>(tag_inner: &'a str, attr_lower: &str) -> Option<&'a str> {
    let bytes = tag_inner.as_bytes();
    let mut pos = 0_usize;
    while let Some(rel) = find_ascii_ci(&tag_inner[pos..], attr_lower) {
        let idx = pos + rel;
        let boundary_ok = idx == 0 || bytes[idx - 1].is_ascii_whitespace();
        let after = idx + attr_lower.len();
        if boundary_ok {
            let rest = &tag_inner[after..];
            let trimmed = rest.trim_start();
            if let Some(after_eq) = trimmed.strip_prefix('=') {
                let val_start = after_eq.trim_start();
                if let Some(quoted) = val_start.strip_prefix('"') {
                    if let Some(end_q) = quoted.find('"') {
                        return Some(&quoted[..end_q]);
                    }
                } else if let Some(quoted) = val_start.strip_prefix('\'') {
                    if let Some(end_q) = quoted.find('\'') {
                        return Some(&quoted[..end_q]);
                    }
                } else {
                    let end = val_start
                        .find(|c: char| c.is_ascii_whitespace() || c == '/' || c == '>')
                        .unwrap_or(val_start.len());
                    if end > 0 {
                        return Some(&val_start[..end]);
                    }
                }
            }
        }
        pos = after.min(tag_inner.len());
    }
    None
}

fn percent_decode_attachment_name(input: &str) -> Option<String> {
    if !input.contains('%') {
        return None;
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0_usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn find_attachment_index(attachments: &[NotebookAttachment], raw_name: &str) -> Option<usize> {
    if let Some(idx) = attachments.iter().position(|a| a.name == raw_name) {
        return Some(idx);
    }
    if let Some(decoded) = percent_decode_attachment_name(raw_name) {
        return attachments.iter().position(|a| a.name == decoded);
    }
    None
}

fn find_attachment_refs(
    source: &str,
    attachments: &[NotebookAttachment],
) -> Vec<AttachmentRef> {
    let mut refs = Vec::new();
    let mut fence: Option<(u8, usize)> = None;
    let mut offset = 0_usize;

    for raw_line in source.split_inclusive('\n') {
        let line_start = offset;
        offset += raw_line.len();
        let line = raw_line.trim_end_matches(['\r', '\n']);

        let leading_spaces = line.bytes().take_while(|&b| b == b' ').count();
        if leading_spaces <= 3 {
            let rest = &line[leading_spaces..];
            if let Some(&ch) = rest.as_bytes().first() {
                if ch == b'`' || ch == b'~' {
                    let run = rest.bytes().take_while(|&b| b == ch).count();
                    if run >= 3 {
                        match fence {
                            None if ch == b'~' || !rest[run..].contains('`') => {
                                fence = Some((ch, run));
                                continue;
                            }
                            Some((fch, frun))
                                if fch == ch && run >= frun && rest[run..].trim().is_empty() =>
                            {
                                fence = None;
                                continue;
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        if fence.is_some() {
            continue;
        }

        let bytes = line.as_bytes();
        let mut pos = 0_usize;
        while pos < line.len() {
            let next_md = line[pos..].find("![").map(|r| pos + r);
            let next_img = find_ascii_ci(&line[pos..], "<img").map(|r| pos + r);
            let (is_md, start) = match (next_md, next_img) {
                (Some(a), Some(b)) if a <= b => (true, a),
                (Some(_), Some(b)) => (false, b),
                (Some(a), None) => (true, a),
                (None, Some(b)) => (false, b),
                (None, None) => break,
            };

            if is_md {
                let Some(close_b_rel) = line[start + 2..].find(']') else {
                    pos = start + 2;
                    continue;
                };
                let close_b = start + 2 + close_b_rel;
                if bytes.get(close_b + 1) != Some(&b'(') {
                    pos = start + 2;
                    continue;
                }
                let mut depth = 1_usize;
                let mut p_idx = close_b + 2;
                let mut close_p = None;
                while p_idx < bytes.len() {
                    match bytes[p_idx] {
                        b'(' => depth += 1,
                        b')' => {
                            depth -= 1;
                            if depth == 0 {
                                close_p = Some(p_idx);
                                break;
                            }
                        }
                        _ => {}
                    }
                    p_idx += 1;
                }
                let Some(close_p) = close_p else {
                    pos = start + 2;
                    continue;
                };
                let alt = &line[start + 2..close_b];
                let raw_target = &line[close_b + 2..close_p];
                if let Some(name) = extract_attachment_name(raw_target) {
                    if let Some(attachment_idx) = find_attachment_index(attachments, name) {
                        refs.push(AttachmentRef {
                            start: line_start + start,
                            end: line_start + close_p + 1,
                            alt: alt.to_owned(),
                            attachment_idx,
                        });
                    }
                    pos = close_p + 1;
                } else {
                    pos = start + 2;
                }
            } else {
                let after_tag = start + 4;
                if !bytes
                    .get(after_tag)
                    .is_some_and(|b| b.is_ascii_whitespace())
                {
                    pos = after_tag.min(line.len());
                    continue;
                }
                let Some(close_gt_rel) = line[after_tag..].find('>') else {
                    pos = after_tag.min(line.len());
                    continue;
                };
                let close_gt = after_tag + close_gt_rel;
                let tag_inner = &line[after_tag..close_gt];
                if let Some(src) = parse_html_attr(tag_inner, "src") {
                    if let Some(name) = extract_attachment_name(src) {
                        if let Some(attachment_idx) = find_attachment_index(attachments, name) {
                            let alt = parse_html_attr(tag_inner, "alt")
                                .unwrap_or("")
                                .to_owned();
                            refs.push(AttachmentRef {
                                start: line_start + start,
                                end: line_start + close_gt + 1,
                                alt,
                                attachment_idx,
                            });
                        }
                        pos = close_gt + 1;
                        continue;
                    }
                }
                pos = after_tag.min(line.len());
            }
        }
    }
    refs
}

pub(super) fn strip_outer_tex_delimiters(raw: &str) -> &str {
    let t = raw.trim();
    if let Some(inner) = t.strip_prefix("$$").and_then(|s| s.strip_suffix("$$")) {
        let inner = inner.trim();
        if !inner.is_empty() {
            return inner;
        }
    }
    if let Some(inner) = t.strip_prefix("\\[").and_then(|s| s.strip_suffix("\\]")) {
        let inner = inner.trim();
        if !inner.is_empty() {
            return inner;
        }
    }
    if let Some(inner) = t.strip_prefix("\\(").and_then(|s| s.strip_suffix("\\)")) {
        let inner = inner.trim();
        if !inner.is_empty() {
            return inner;
        }
    }
    if t.len() >= 2 && t.starts_with('$') && t.ends_with('$') && !t[1..t.len() - 1].contains('$') {
        let inner = t[1..t.len() - 1].trim();
        if !inner.is_empty() {
            return inner;
        }
    }
    t
}

fn to_superscript_char(c: char) -> Option<char> {
    Some(match c {
        '0' => '⁰',
        '1' => '¹',
        '2' => '²',
        '3' => '³',
        '4' => '⁴',
        '5' => '⁵',
        '6' => '⁶',
        '7' => '⁷',
        '8' => '⁸',
        '9' => '⁹',
        '+' => '⁺',
        '-' | '−' => '⁻',
        '=' => '⁼',
        '(' => '⁽',
        ')' => '⁾',
        'a' => 'ᵃ',
        'b' => 'ᵇ',
        'c' => 'ᶜ',
        'd' => 'ᵈ',
        'e' => 'ᵉ',
        'f' => 'ᶠ',
        'g' => 'ᵍ',
        'h' => 'ʰ',
        'i' => 'ⁱ',
        'j' => 'ʲ',
        'k' => 'ᵏ',
        'l' => 'ˡ',
        'm' => 'ᵐ',
        'n' => 'ⁿ',
        'o' => 'ᵒ',
        'p' => 'ᵖ',
        'r' => 'ʳ',
        's' => 'ˢ',
        't' => 'ᵗ',
        'u' => 'ᵘ',
        'v' => 'ᵛ',
        'w' => 'ʷ',
        'x' => 'ˣ',
        'y' => 'ʸ',
        'z' => 'ᶻ',
        'A' => 'ᴬ',
        'B' => 'ᴮ',
        'D' => 'ᴰ',
        'E' => 'ᴱ',
        'G' => 'ᴳ',
        'H' => 'ᴴ',
        'I' => 'ᴵ',
        'J' => 'ᴶ',
        'K' => 'ᴷ',
        'L' => 'ᴸ',
        'M' => 'ᴹ',
        'N' => 'ᴺ',
        'O' => 'ᴼ',
        'P' => 'ᴾ',
        'R' => 'ᴿ',
        'T' => 'ᵀ',
        'U' => 'ᵁ',
        'V' => 'ⱽ',
        'W' => 'ᵂ',
        'β' => 'ᵝ',
        'γ' => 'ᵞ',
        'δ' => 'ᵟ',
        'θ' => 'ᶿ',
        'φ' => 'ᵠ',
        'χ' => 'ᵡ',
        '*' => '⁎',
        _ => return None,
    })
}

fn to_subscript_char(c: char) -> Option<char> {
    Some(match c {
        '0' => '₀',
        '1' => '₁',
        '2' => '₂',
        '3' => '₃',
        '4' => '₄',
        '5' => '₅',
        '6' => '₆',
        '7' => '₇',
        '8' => '₈',
        '9' => '₉',
        '+' => '₊',
        '-' | '−' => '₋',
        '=' => '₌',
        '(' => '₍',
        ')' => '₎',
        'a' => 'ₐ',
        'e' => 'ₑ',
        'h' => 'ₕ',
        'i' => 'ᵢ',
        'j' => 'ⱼ',
        'k' => 'ₖ',
        'l' => 'ₗ',
        'm' => 'ₘ',
        'n' => 'ₙ',
        'o' => 'ₒ',
        'p' => 'ₚ',
        'r' => 'ᵣ',
        's' => 'ₛ',
        't' => 'ₜ',
        'u' => 'ᵤ',
        'v' => 'ᵥ',
        'x' => 'ₓ',
        'β' => 'ᵦ',
        'γ' => 'ᵧ',
        'ρ' => 'ᵨ',
        'φ' => 'ᵩ',
        'χ' => 'ᵪ',
        _ => return None,
    })
}

fn tex_command_to_unicode(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        // Greek lowercase
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" | "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" | "vartheta" => "θ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "pi" | "varpi" => "π",
        "rho" | "varrho" => "ρ",
        "sigma" | "varsigma" => "σ",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" | "varphi" => "φ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        // Greek uppercase
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Xi" => "Ξ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Upsilon" => "Υ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        // Big operators & calculus
        "sum" => "∑",
        "prod" => "∏",
        "coprod" => "∐",
        "int" => "∫",
        "iint" => "∬",
        "iiint" => "∭",
        "oint" => "∮",
        "partial" => "∂",
        "nabla" => "∇",
        "infty" => "∞",
        "hbar" => "ℏ",
        "ell" => "ℓ",
        "Re" => "ℜ",
        "Im" => "ℑ",
        "aleph" => "ℵ",
        "wp" => "℘",
        // Binary ops & punctuation
        "cdot" => "·",
        "cdots" => "⋯",
        "ldots" | "dots" => "…",
        "vdots" => "⋮",
        "ddots" => "⋱",
        "times" => "×",
        "div" => "÷",
        "pm" => "±",
        "mp" => "∓",
        "ast" | "star" => "∗",
        "circ" => "∘",
        "bullet" => "•",
        "oplus" => "⊕",
        "otimes" => "⊗",
        "odot" => "⊙",
        "dagger" => "†",
        "ddagger" => "‡",
        // Relations
        "le" | "leq" | "leqslant" => "≤",
        "ge" | "geq" | "geqslant" => "≥",
        "ne" | "neq" => "≠",
        "approx" => "≈",
        "equiv" => "≡",
        "sim" => "∼",
        "simeq" => "≃",
        "cong" => "≅",
        "propto" => "∝",
        "ll" => "≪",
        "gg" => "≫",
        "perp" => "⊥",
        "parallel" => "∥",
        "mid" => "∣",
        // Sets & logic
        "in" => "∈",
        "notin" => "∉",
        "ni" => "∋",
        "subset" => "⊂",
        "supset" => "⊃",
        "subseteq" => "⊆",
        "supseteq" => "⊇",
        "cup" | "bigcup" => "∪",
        "cap" | "bigcap" => "∩",
        "emptyset" | "varnothing" => "∅",
        "setminus" => "∖",
        "forall" => "∀",
        "exists" => "∃",
        "nexists" => "∄",
        "neg" | "lnot" => "¬",
        "land" | "wedge" => "∧",
        "lor" | "vee" => "∨",
        "top" => "⊤",
        "bot" => "⊥",
        "vdash" => "⊢",
        "models" => "⊨",
        "therefore" => "∴",
        "because" => "∵",
        // Arrows
        "to" | "rightarrow" => "→",
        "leftarrow" | "gets" => "←",
        "leftrightarrow" => "↔",
        "Rightarrow" | "implies" => "⇒",
        "Leftarrow" => "⇐",
        "Leftrightarrow" | "iff" => "⇔",
        "mapsto" => "↦",
        "uparrow" => "↑",
        "downarrow" => "↓",
        // Delimiters & misc symbols
        "langle" => "⟨",
        "rangle" => "⟩",
        "lfloor" => "⌊",
        "rfloor" => "⌋",
        "lceil" => "⌈",
        "rceil" => "⌉",
        "angle" => "∠",
        "triangle" => "△",
        "prime" => "′",
        "degree" => "°",
        // Standard named functions
        "sin" => "sin",
        "cos" => "cos",
        "tan" => "tan",
        "cot" => "cot",
        "sec" => "sec",
        "csc" => "csc",
        "arcsin" => "arcsin",
        "arccos" => "arccos",
        "arctan" => "arctan",
        "sinh" => "sinh",
        "cosh" => "cosh",
        "tanh" => "tanh",
        "log" => "log",
        "ln" => "ln",
        "exp" => "exp",
        "lim" => "lim",
        "limsup" => "lim sup",
        "liminf" => "lim inf",
        "sup" => "sup",
        "inf" => "inf",
        "min" => "min",
        "max" => "max",
        "arg" => "arg",
        "det" => "det",
        "dim" => "dim",
        "gcd" => "gcd",
        "hom" => "hom",
        "ker" => "ker",
        "Pr" => "Pr",
        "deg" => "deg",
        "mod" | "bmod" => "mod",
        _ => return None,
    })
}

fn skip_ascii_horiz_ws(s: &str, mut pos: usize) -> usize {
    let bytes = s.as_bytes();
    while pos < bytes.len() && matches!(bytes[pos], b' ' | b'\t') {
        pos += 1;
    }
    pos
}

fn extract_tex_arg(s: &str, pos: usize) -> Option<(&str, usize)> {
    let start = skip_ascii_horiz_ws(s, pos);
    let rest = s.get(start..)?;
    if rest.is_empty() {
        return None;
    }
    if let Some(after_open) = rest.strip_prefix('{') {
        let mut depth = 1_usize;
        let mut iter = after_open.char_indices().peekable();
        while let Some((rel, ch)) = iter.next() {
            if ch == '\\' {
                let _ = iter.next();
                continue;
            }
            if ch == '{' {
                depth += 1;
            } else if ch == '}' {
                depth -= 1;
                if depth == 0 {
                    let inner = &after_open[..rel];
                    return Some((inner, start + 1 + rel + 1));
                }
            }
        }
        return Some((after_open, s.len()));
    }
    if let Some(after_bs) = rest.strip_prefix('\\') {
        let mut cmd_len = 0_usize;
        for (rel, ch) in after_bs.char_indices() {
            if ch.is_ascii_alphabetic() {
                cmd_len = rel + 1;
            } else {
                if cmd_len == 0 {
                    cmd_len = ch.len_utf8();
                }
                break;
            }
        }
        let end = start + 1 + cmd_len;
        return Some((&s[start..end], end));
    }
    let ch = rest.chars().next()?;
    let end = start + ch.len_utf8();
    Some((&s[start..end], end))
}

fn extract_tex_bracket_arg(s: &str, pos: usize) -> Option<(&str, usize)> {
    let start = skip_ascii_horiz_ws(s, pos);
    let rest = s.get(start..)?;
    let after_open = rest.strip_prefix('[')?;
    let mut depth = 1_usize;
    for (rel, ch) in after_open.char_indices() {
        if ch == '[' {
            depth += 1;
        } else if ch == ']' {
            depth -= 1;
            if depth == 0 {
                return Some((&after_open[..rel], start + 1 + rel + 1));
            }
        }
    }
    None
}

fn push_spaced_char(out: &mut String, ch: char) {
    if ch == ' ' {
        if !out.is_empty() && !out.ends_with([' ', '\n', '(', '[', '{']) {
            out.push(' ');
        }
    } else {
        out.push(ch);
    }
}

fn convert_tex_expr(input: &str, depth: usize, out: &mut String) {
    if depth > 24 {
        out.push_str(input);
        return;
    }
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0_usize;

    while i < len {
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        match ch {
            '\\' => {
                let after = i + 1;
                if after >= len {
                    break;
                }
                let Some(next_ch) = input[after..].chars().next() else {
                    break;
                };
                if next_ch == '\\' {
                    // Line break `\\` optionally followed by `[6pt]`
                    while out.ends_with(' ') {
                        out.pop();
                    }
                    out.push('\n');
                    i = after + 1;
                    if let Some((_, next_pos)) = extract_tex_bracket_arg(input, i) {
                        i = next_pos;
                    }
                    continue;
                }
                if !next_ch.is_ascii_alphabetic() {
                    i = after + next_ch.len_utf8();
                    match next_ch {
                        ',' | ':' | ';' | ' ' => push_spaced_char(out, ' '),
                        '!' => {}
                        '{' | '}' | '%' | '_' | '&' | '#' | '$' => out.push(next_ch),
                        '|' => out.push('‖'),
                        _ => out.push(next_ch),
                    }
                    continue;
                }
                let cmd_start = after;
                let mut cmd_end = after;
                while cmd_end < len && bytes[cmd_end].is_ascii_alphabetic() {
                    cmd_end += 1;
                }
                let cmd = &input[cmd_start..cmd_end];
                i = cmd_end;

                match cmd {
                    "quad" => {
                        while out.ends_with(' ') {
                            out.pop();
                        }
                        out.push_str("  ");
                    }
                    "qquad" => {
                        while out.ends_with(' ') {
                            out.pop();
                        }
                        out.push_str("    ");
                    }
                    "displaystyle" | "textstyle" | "scriptstyle" | "scriptscriptstyle"
                    | "limits" | "nolimits" => {}
                    "left" | "right" | "big" | "Big" | "bigg" | "Bigg" | "bigl" | "bigr"
                    | "Bigl" | "Bigr" | "biggl" | "biggr" | "Biggl" | "Biggr" => {
                        let p = skip_ascii_horiz_ws(input, i);
                        if input.as_bytes().get(p) == Some(&b'.') {
                            i = p + 1;
                        }
                    }
                    "begin" | "end" => {
                        if let Some((env, next_pos)) = extract_tex_arg(input, i) {
                            i = next_pos;
                            if cmd == "begin" && env.trim() == "cases" {
                                out.push_str("{ ");
                            }
                        }
                    }
                    "frac" | "dfrac" | "tfrac" | "cfrac" => {
                        if let Some((num_raw, p1)) = extract_tex_arg(input, i) {
                            if let Some((den_raw, p2)) = extract_tex_arg(input, p1) {
                                i = p2;
                                let mut num_s = String::new();
                                convert_tex_expr(num_raw, depth + 1, &mut num_s);
                                let mut den_s = String::new();
                                convert_tex_expr(den_raw, depth + 1, &mut den_s);
                                out.push('(');
                                out.push_str(num_s.trim());
                                out.push_str(") / (");
                                out.push_str(den_s.trim());
                                out.push(')');
                                continue;
                            }
                        }
                        out.push('\\');
                        out.push_str(cmd);
                    }
                    "binom" | "dbinom" | "tbinom" => {
                        if let Some((n_raw, p1)) = extract_tex_arg(input, i) {
                            if let Some((k_raw, p2)) = extract_tex_arg(input, p1) {
                                i = p2;
                                let mut n_s = String::new();
                                convert_tex_expr(n_raw, depth + 1, &mut n_s);
                                let mut k_s = String::new();
                                convert_tex_expr(k_raw, depth + 1, &mut k_s);
                                out.push_str("C(");
                                out.push_str(n_s.trim());
                                out.push_str(", ");
                                out.push_str(k_s.trim());
                                out.push(')');
                                continue;
                            }
                        }
                        out.push('\\');
                        out.push_str(cmd);
                    }
                    "sqrt" => {
                        let mut root_idx = String::new();
                        if let Some((idx_raw, p0)) = extract_tex_bracket_arg(input, i) {
                            i = p0;
                            convert_tex_expr(idx_raw, depth + 1, &mut root_idx);
                        }
                        if let Some((arg_raw, p1)) = extract_tex_arg(input, i) {
                            i = p1;
                            if !root_idx.trim().is_empty() {
                                let trimmed_idx = root_idx.trim();
                                if trimmed_idx.chars().all(|c| to_superscript_char(c).is_some()) {
                                    for c in trimmed_idx.chars() {
                                        if let Some(sc) = to_superscript_char(c) {
                                            out.push(sc);
                                        }
                                    }
                                } else {
                                    out.push('(');
                                    out.push_str(trimmed_idx);
                                    out.push(')');
                                }
                            }
                            let mut inner = String::new();
                            convert_tex_expr(arg_raw, depth + 1, &mut inner);
                            let inner_t = inner.trim();
                            out.push('√');
                            if inner_t.chars().count() <= 1 {
                                out.push_str(inner_t);
                            } else {
                                out.push('(');
                                out.push_str(inner_t);
                                out.push(')');
                            }
                        } else {
                            out.push('√');
                        }
                    }
                    "mathbb" => {
                        if let Some((arg_raw, p1)) = extract_tex_arg(input, i) {
                            i = p1;
                            for c in arg_raw.trim().chars() {
                                let mapped = match c {
                                    'R' => 'ℝ',
                                    'N' => 'ℕ',
                                    'Z' => 'ℤ',
                                    'Q' => 'ℚ',
                                    'C' => 'ℂ',
                                    'E' => '𝔼',
                                    'P' => 'ℙ',
                                    'H' => 'ℍ',
                                    'F' => '𝔽',
                                    other => other,
                                };
                                out.push(mapped);
                            }
                        }
                    }
                    "text" | "textrm" | "textit" | "textbf" | "mbox" | "hbox" => {
                        if let Some((arg_raw, p1)) = extract_tex_arg(input, i) {
                            i = p1;
                            out.push_str(arg_raw);
                        }
                    }
                    "mathrm" | "mathbf" | "boldsymbol" | "mathit" | "mathsf" | "texttt"
                    | "mathcal" | "mathfrak" | "operatorname" | "bm" => {
                        if let Some((arg_raw, p1)) = extract_tex_arg(input, i) {
                            i = p1;
                            convert_tex_expr(arg_raw, depth + 1, out);
                        }
                    }
                    "hat" | "widehat" | "bar" | "overline" | "vec" | "tilde" | "widetilde"
                    | "dot" | "ddot" => {
                        if let Some((arg_raw, p1)) = extract_tex_arg(input, i) {
                            i = p1;
                            let mut inner = String::new();
                            convert_tex_expr(arg_raw, depth + 1, &mut inner);
                            let inner_t = inner.trim();
                            let combining = match cmd {
                                "hat" | "widehat" => '\u{0302}',
                                "bar" | "overline" => '\u{0304}',
                                "vec" => '\u{20D7}',
                                "tilde" | "widetilde" => '\u{0303}',
                                "dot" => '\u{0307}',
                                _ => '\u{0308}',
                            };
                            if inner_t.chars().count() == 1 {
                                out.push_str(inner_t);
                                out.push(combining);
                            } else {
                                out.push_str(inner_t);
                            }
                        }
                    }
                    "not" => {
                        let p = skip_ascii_horiz_ws(input, i);
                        if input[p..].starts_with('=') {
                            out.push('≠');
                            i = p + 1;
                        } else if input[p..].starts_with("\\in") {
                            out.push('∉');
                            i = p + 3;
                        } else if input[p..].starts_with("\\equiv") {
                            out.push('≢');
                            i = p + 6;
                        } else if input[p..].starts_with("\\subset") {
                            out.push('⊄');
                            i = p + 7;
                        } else {
                            out.push('¬');
                        }
                    }
                    _ => {
                        if let Some(sym) = tex_command_to_unicode(cmd) {
                            out.push_str(sym);
                        } else {
                            out.push('\\');
                            out.push_str(cmd);
                        }
                    }
                }
            }
            '^' | '_' => {
                let is_sup = ch == '^';
                i += 1;
                if let Some((arg_raw, next_pos)) = extract_tex_arg(input, i) {
                    i = next_pos;
                    let mut inner = String::new();
                    convert_tex_expr(arg_raw, depth + 1, &mut inner);
                    let trimmed = inner.trim();
                    let mapper: fn(char) -> Option<char> = if is_sup {
                        to_superscript_char
                    } else {
                        to_subscript_char
                    };
                    if !trimmed.is_empty()
                        && trimmed.chars().all(|c| c == ' ' || mapper(c).is_some())
                    {
                        for c in trimmed.chars() {
                            if let Some(mapped) = mapper(c) {
                                out.push(mapped);
                            }
                        }
                    } else if trimmed.chars().count() <= 1 {
                        out.push(ch);
                        out.push_str(trimmed);
                    } else {
                        out.push(ch);
                        out.push('(');
                        out.push_str(trimmed);
                        out.push(')');
                    }
                } else {
                    out.push(ch);
                }
            }
            '{' | '}' => {
                i += 1;
            }
            '&' | '~' => {
                push_spaced_char(out, ' ');
                i += 1;
            }
            '\r' => {
                i += 1;
            }
            '\n' => {
                push_spaced_char(out, ' ');
                i += 1;
            }
            c if c.is_ascii_whitespace() => {
                push_spaced_char(out, ' ');
                i += c.len_utf8();
            }
            _ => {
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
}

pub(super) fn format_tex_unicode(raw: &str) -> String {
    let stripped = strip_outer_tex_delimiters(raw);
    let mut out = String::with_capacity(stripped.len());
    convert_tex_expr(stripped, 0, &mut out);
    let cleaned = out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if cleaned.is_empty() {
        stripped.to_owned()
    } else {
        cleaned
    }
}

fn join_nb_strings(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Array(items) => {
            let mut out = String::new();
            for item in items {
                if let Some(s) = item.as_str() {
                    out.push_str(s);
                }
            }
            out
        }
        _ => String::new(),
    }
}

fn parse_cell_outputs(outputs_val: Option<&Value>) -> Vec<CellOutput> {
    let Some(items) = outputs_val.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut parsed: Vec<CellOutput> = Vec::new();
    let mut pending_stream: Option<(StreamKind, String)> = None;
    let flush_stream =
        |pending: &mut Option<(StreamKind, String)>, out: &mut Vec<CellOutput>| {
            if let Some((kind, raw)) = pending.take() {
                let (text, styled_lines) = parse_ansi_lines(&raw);
                if !text.is_empty() {
                    out.push(CellOutput::Stream {
                        kind,
                        text,
                        styled_lines,
                    });
                }
            }
        };

    for out_val in items {
        let Some(obj) = out_val.as_object() else {
            continue;
        };
        let output_type = obj
            .get("output_type")
            .and_then(Value::as_str)
            .unwrap_or("");
        match output_type {
            "stream" => {
                let kind = match obj
                    .get("name")
                    .or_else(|| obj.get("stream"))
                    .and_then(Value::as_str)
                {
                    Some("stderr") => StreamKind::Stderr,
                    _ => StreamKind::Stdout,
                };
                let raw = obj.get("text").map(join_nb_strings).unwrap_or_default();
                if raw.is_empty() {
                    continue;
                }
                // Coalesce consecutive raw streams of identical kind before ANSI parsing
                // so SGR state and carriage-return overwrites work seamlessly across chunks.
                if let Some((prev_kind, prev_raw)) = pending_stream.as_mut() {
                    if *prev_kind == kind {
                        prev_raw.push_str(&raw);
                        continue;
                    }
                }
                flush_stream(&mut pending_stream, &mut parsed);
                pending_stream = Some((kind, raw));
            }
            "error" | "pyerr" => {
                flush_stream(&mut pending_stream, &mut parsed);
                let ename = strip_ansi(
                    obj.get("ename")
                        .and_then(Value::as_str)
                        .unwrap_or("Error"),
                );
                let evalue = strip_ansi(obj.get("evalue").and_then(Value::as_str).unwrap_or(""));
                let mut raw_tb = String::new();
                let mut any_tb = false;
                if let Some(arr) = obj.get("traceback").and_then(Value::as_array) {
                    for line in arr {
                        if let Some(s) = line.as_str() {
                            if any_tb {
                                raw_tb.push('\n');
                            }
                            raw_tb.push_str(s);
                            any_tb = true;
                        }
                    }
                }
                let (plain_traceback, styled_traceback) = if raw_tb.is_empty() {
                    (String::new(), Vec::new())
                } else {
                    parse_ansi_lines(&raw_tb)
                };
                let traceback: Vec<String> =
                    if plain_traceback.is_empty() && styled_traceback.is_empty() {
                        Vec::new()
                    } else {
                        plain_traceback.split('\n').map(str::to_owned).collect()
                    };
                parsed.push(CellOutput::Error {
                    ename,
                    evalue,
                    traceback,
                    plain_traceback,
                    styled_traceback,
                });
            }
            "execute_result" | "display_data" | "pyout" => {
                flush_stream(&mut pending_stream, &mut parsed);
                let execution_count = obj
                    .get("execution_count")
                    .or_else(|| obj.get("prompt_number"))
                    .and_then(Value::as_i64);
                let data = obj.get("data").and_then(Value::as_object).unwrap_or(obj);
                let images: Vec<NotebookImage> = decode_best_image(data).into_iter().collect();

                let markdown = data
                    .get("text/markdown")
                    .map(join_nb_strings)
                    .filter(|s| !s.trim().is_empty());

                let latex = data
                    .get("text/latex")
                    .or_else(|| data.get("latex"))
                    .map(join_nb_strings)
                    .filter(|s| !s.trim().is_empty());
                let latex_unicode = latex.as_deref().map(format_tex_unicode);

                let html = data
                    .get("text/html")
                    .or_else(|| data.get("html"))
                    .map(join_nb_strings)
                    .filter(|s| !s.trim().is_empty())
                    .map(|raw| html_view::PassiveFragment::parse(&raw))
                    .filter(|frag| !frag.is_empty())
                    .map(|fragment| {
                        let plain_text = fragment.plain_text();
                        HtmlOutput {
                            fragment,
                            plain_text,
                        }
                    });

                let json = data
                    .get("application/json")
                    .and_then(|v| serde_json::to_string_pretty(v).ok())
                    .filter(|s| !s.trim().is_empty());

                let (plain, styled_plain) = match data
                    .get("text/plain")
                    .or_else(|| data.get("text"))
                    .map(join_nb_strings)
                {
                    Some(raw) => {
                        let (cleaned, lines) = parse_ansi_lines(&raw);
                        if cleaned.trim().is_empty() {
                            (None, Vec::new())
                        } else {
                            (Some(cleaned), lines)
                        }
                    }
                    None => (None, Vec::new()),
                };

                if !images.is_empty()
                    || markdown.is_some()
                    || latex.is_some()
                    || html.is_some()
                    || json.is_some()
                    || plain.is_some()
                {
                    parsed.push(CellOutput::Display(Box::new(DisplayOutput {
                        execution_count,
                        images,
                        markdown,
                        latex,
                        latex_unicode,
                        html,
                        json,
                        plain,
                        styled_plain,
                    })));
                }
            }
            _ => {}
        }
    }
    flush_stream(&mut pending_stream, &mut parsed);
    parsed
}

fn parse_cell_attachments(attachments_val: Option<&Value>) -> Vec<NotebookAttachment> {
    let Some(map) = attachments_val.and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(map.len());
    for (name, bundle_val) in map {
        if let Some(bundle) = bundle_val.as_object() {
            if let Some(image) = decode_best_image(bundle) {
                out.push(NotebookAttachment {
                    name: name.clone(),
                    image,
                });
            }
        }
    }
    out
}

/// Collect decodable image candidates from a Jupyter MIME bundle in
/// quality/fidelity order (SVG -> PNG -> WebP -> JPEG -> GIF) without
/// eagerly decoding pixels at notebook open time.
fn decode_best_image(data: &serde_json::Map<String, Value>) -> Option<NotebookImage> {
    let mut candidates: Vec<NotebookImageCandidate> = Vec::new();
    let mut first_label: &'static str = "Image";

    if let Some(svg_val) = data.get("image/svg+xml").or_else(|| data.get("svg")) {
        let raw = join_nb_strings(svg_val);
        if !raw.trim().is_empty() {
            if candidates.is_empty() {
                first_label = "SVG";
            }
            candidates.push(NotebookImageCandidate::Svg(raw));
        }
    }
    if let Some(png_val) = data.get("image/png").or_else(|| data.get("png")) {
        let b64 = join_nb_strings(png_val);
        if !b64.trim().is_empty() {
            if candidates.is_empty() {
                first_label = "PNG";
            }
            candidates.push(NotebookImageCandidate::Raster {
                b64,
                format: image::ImageFormat::Png,
                label: "PNG",
            });
        }
    }
    if let Some(webp_val) = data.get("image/webp").or_else(|| data.get("webp")) {
        let b64 = join_nb_strings(webp_val);
        if !b64.trim().is_empty() {
            if candidates.is_empty() {
                first_label = "WebP";
            }
            candidates.push(NotebookImageCandidate::Raster {
                b64,
                format: image::ImageFormat::WebP,
                label: "WebP",
            });
        }
    }
    if let Some(jpg_val) = data
        .get("image/jpeg")
        .or_else(|| data.get("image/jpg"))
        .or_else(|| data.get("jpeg"))
    {
        let b64 = join_nb_strings(jpg_val);
        if !b64.trim().is_empty() {
            if candidates.is_empty() {
                first_label = "JPEG";
            }
            candidates.push(NotebookImageCandidate::Raster {
                b64,
                format: image::ImageFormat::Jpeg,
                label: "JPEG",
            });
        }
    }
    if let Some(gif_val) = data.get("image/gif").or_else(|| data.get("gif")) {
        let b64 = join_nb_strings(gif_val);
        if !b64.trim().is_empty() {
            if candidates.is_empty() {
                first_label = "GIF";
            }
            candidates.push(NotebookImageCandidate::Raster {
                b64,
                format: image::ImageFormat::Gif,
                label: "GIF",
            });
        }
    }

    if candidates.is_empty() {
        return None;
    }

    Some(NotebookImage {
        format_label: first_label,
        orig_w: 0,
        orig_h: 0,
        needs_paper_backing: first_label == "SVG",
        candidates,
        error: None,
    })
}

fn decode_base64_payload(raw: &str, max_decoded_bytes: usize) -> Result<Vec<u8>, String> {
    let trimmed = raw.trim();
    let payload = if let Some((_, after)) = trimmed.split_once(";base64,") {
        after
    } else {
        trimmed
    };
    let max_b64_len = max_decoded_bytes
        .div_ceil(3)
        .saturating_mul(4);
    let mut cleaned = Vec::with_capacity(payload.len().min(max_b64_len));
    for b in payload.bytes() {
        if !b.is_ascii_whitespace() {
            if cleaned.len() >= max_b64_len {
                return Err(format!(
                    "Embedded image exceeds the {} MiB preview budget.",
                    max_decoded_bytes / (1024 * 1024)
                ));
            }
            cleaned.push(b);
        }
    }
    let decoded = STANDARD
        .decode(&cleaned)
        .map_err(|e| format!("Invalid base64 image payload: {e}"))?;
    if decoded.len() > max_decoded_bytes {
        return Err(format!(
            "Decoded image exceeds the {} MiB preview budget.",
            max_decoded_bytes / (1024 * 1024)
        ));
    }
    Ok(decoded)
}

fn decode_raster_image_pixels(
    b64: &str,
    format: image::ImageFormat,
) -> Result<(u32, u32, bool, egui::ColorImage), String> {
    let bytes = decode_base64_payload(b64, MAX_IMAGE_BYTES)?;
    let make_reader = || {
        let mut r = image::ImageReader::new(Cursor::new(&bytes));
        r.set_format(format);
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(16_384);
        limits.max_image_height = Some(16_384);
        limits.max_alloc = Some(256 * 1024 * 1024);
        r.limits(limits);
        r
    };
    let (w, h) = make_reader()
        .into_dimensions()
        .map_err(|e| e.to_string())?;
    if w == 0 || h == 0 || u64::from(w) * u64::from(h) > MAX_IMAGE_PIXELS {
        return Err(format!("{w} × {h} px exceeds the inline image pixel budget."));
    }
    let decoded = make_reader().decode().map_err(|e| e.to_string())?;
    let display = if w.max(h) > MAX_IMAGE_SIDE {
        decoded.thumbnail(MAX_IMAGE_SIDE, MAX_IMAGE_SIDE)
    } else {
        decoded
    }
    .into_rgba8();
    let has_transparency = display.as_raw().chunks_exact(4).any(|px| px[3] < 255);
    let img = egui::ColorImage::from_rgba_unmultiplied(
        [display.width() as usize, display.height() as usize],
        display.as_raw(),
    );
    Ok((w, h, has_transparency, img))
}

fn decode_svg_image_pixels(raw: &str) -> Result<(u32, u32, egui::ColorImage), String> {
    let trimmed = raw.trim();
    let owned_bytes: Vec<u8>;
    let svg_bytes: &[u8] = if trimmed.starts_with('<') {
        if trimmed.len() > MAX_SVG_BYTES {
            return Err("Embedded SVG exceeds the 8 MiB preview budget.".into());
        }
        trimmed.as_bytes()
    } else {
        owned_bytes = decode_base64_payload(trimmed, MAX_SVG_BYTES)?;
        &owned_bytes
    };
    let preview = ai_personas::vector_preview::render(svg_bytes, 2.0_f32, None)?;
    let pixmap = preview.pixels;
    let (w, h) = (pixmap.width(), pixmap.height());
    let img = egui::ColorImage::from_rgba_premultiplied(
        [w as usize, h as usize],
        pixmap.data(),
    );
    Ok((w, h, img))
}

fn advance_utf8_char(input: &str, i: usize) -> usize {
    if i >= input.len() {
        return input.len();
    }
    let b = input.as_bytes()[i];
    if b < 128 {
        i + 1
    } else if let Some(ch) = input[i..].chars().next() {
        i + ch.len_utf8()
    } else {
        input.len()
    }
}

/// Strip ANSI CSI/OSC/ESC terminal control sequences and normalize `\r\n` / `\r`
/// carriage-return overwrites cleanly for notebook streams and tracebacks.
fn strip_ansi(input: &str) -> String {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut cleaned = String::with_capacity(len);
    let mut i = 0_usize;
    while i < len {
        let b = bytes[i];
        if b == 0x1B {
            i += 1;
            if i >= len {
                break;
            }
            match bytes[i] {
                b'[' => {
                    // CSI: ESC [ <params 0x30..=0x3F>* <interm 0x20..=0x2F>* <final 0x40..=0x7E>
                    i += 1;
                    while i < len {
                        if (0x40..=0x7E).contains(&bytes[i]) {
                            i += 1;
                            break;
                        }
                        i = advance_utf8_char(input, i);
                    }
                }
                b']' => {
                    // OSC: ESC ] ... (BEL | ESC \)
                    i += 1;
                    while i < len {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1B && bytes.get(i + 1) == Some(&b'\\') {
                            i += 2;
                            break;
                        }
                        i = advance_utf8_char(input, i);
                    }
                }
                b'(' | b')' | b'*' | b'+' => {
                    // Character set selection (ESC ( B); advance by full UTF-8 char to stay on boundary.
                    i += 1;
                    i = advance_utf8_char(input, i);
                }
                _ => {
                    // Single-character ESC sequence; advance by full UTF-8 char if non-ASCII.
                    i = advance_utf8_char(input, i);
                }
            }
            continue;
        }
        if b == b'\r' {
            if bytes.get(i + 1) == Some(&b'\n') {
                cleaned.push('\n');
                i += 2;
            } else {
                // Carriage return overwrite (e.g. tqdm progress bars): drop current line content.
                if let Some(last_nl) = cleaned.rfind('\n') {
                    cleaned.truncate(last_nl + 1);
                } else {
                    cleaned.clear();
                }
                i += 1;
            }
            continue;
        }
        if b < 128 {
            cleaned.push(b as char);
            i += 1;
        } else if let Some(ch) = input[i..].chars().next() {
            cleaned.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    cleaned
}

fn ansi_color_from_256_basic(n: u16) -> Option<AnsiColor> {
    Some(match n {
        0 => AnsiColor::Black,
        1 => AnsiColor::Red,
        2 => AnsiColor::Green,
        3 => AnsiColor::Yellow,
        4 => AnsiColor::Blue,
        5 => AnsiColor::Magenta,
        6 => AnsiColor::Cyan,
        7 => AnsiColor::White,
        8 => AnsiColor::BrightBlack,
        9 => AnsiColor::BrightRed,
        10 => AnsiColor::BrightGreen,
        11 => AnsiColor::BrightYellow,
        12 => AnsiColor::BrightBlue,
        13 => AnsiColor::BrightMagenta,
        14 => AnsiColor::BrightCyan,
        15 => AnsiColor::BrightWhite,
        _ => return None,
    })
}

fn apply_ansi_sgr(style: &mut AnsiStyle, params: &str) {
    if params.is_empty() {
        *style = AnsiStyle::default();
        return;
    }
    if !params
        .bytes()
        .all(|c| c.is_ascii_digit() || c == b';' || c == b':')
    {
        return;
    }
    let parts: Vec<&str> = params.split(';').collect();
    let mut idx = 0_usize;
    while idx < parts.len() {
        let part = parts[idx];
        if part.contains(':') {
            idx += 1;
            continue;
        }
        let code: u16 = if part.is_empty() {
            0
        } else if let Ok(v) = part.parse::<u16>() {
            v
        } else {
            idx += 1;
            continue;
        };
        match code {
            0 => *style = AnsiStyle::default(),
            1 => style.bold = true,
            2 => style.dim = true,
            22 => {
                style.bold = false;
                style.dim = false;
            }
            30 => style.fg = AnsiColor::Black,
            31 => style.fg = AnsiColor::Red,
            32 => style.fg = AnsiColor::Green,
            33 => style.fg = AnsiColor::Yellow,
            34 => style.fg = AnsiColor::Blue,
            35 => style.fg = AnsiColor::Magenta,
            36 => style.fg = AnsiColor::Cyan,
            37 => style.fg = AnsiColor::White,
            39 => style.fg = AnsiColor::Default,
            90 => style.fg = AnsiColor::BrightBlack,
            91 => style.fg = AnsiColor::BrightRed,
            92 => style.fg = AnsiColor::BrightGreen,
            93 => style.fg = AnsiColor::BrightYellow,
            94 => style.fg = AnsiColor::BrightBlue,
            95 => style.fg = AnsiColor::BrightMagenta,
            96 => style.fg = AnsiColor::BrightCyan,
            97 => style.fg = AnsiColor::BrightWhite,
            38 | 48 | 58 => {
                // Skip extended 256-color (`5;n`) or 24-bit RGB (`2;r;g;b`) payloads so
                // their arguments are never misinterpreted as bold/dim/color SGR flags.
                let next = parts.get(idx + 1).and_then(|s| s.parse::<u16>().ok());
                if next == Some(5) {
                    if code == 38 {
                        if let Some(n) = parts.get(idx + 2).and_then(|s| s.parse::<u16>().ok()) {
                            if let Some(c) = ansi_color_from_256_basic(n) {
                                style.fg = c;
                            }
                        }
                    }
                    idx += 3;
                    continue;
                } else if next == Some(2) {
                    idx += 5;
                    continue;
                }
            }
            _ => {}
        }
        idx += 1;
    }
}

fn push_ansi_span(lines: &mut [Vec<AnsiSpan>], text: &str, style: AnsiStyle) {
    if text.is_empty() {
        return;
    }
    let Some(line) = lines.last_mut() else {
        return;
    };
    if let Some(last) = line.last_mut() {
        if last.style == style {
            last.text.push_str(text);
            return;
        }
    }
    line.push(AnsiSpan {
        text: text.to_owned(),
        style,
    });
}

/// Parse ANSI SGR color/style sequences (`0`, `1`, `2`, `22`, `30-37`, `39`, `90-97`)
/// into per-line styled spans while safely stripping all other CSI/OSC/DCS/ESC sequences
/// and normalizing `\r\n` / `\r` carriage-return overwrites without any UTF-8 boundary panics.
fn parse_ansi_lines(input: &str) -> (String, Vec<Vec<AnsiSpan>>) {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut lines: Vec<Vec<AnsiSpan>> = vec![Vec::new()];
    let mut style = AnsiStyle::default();
    let mut i = 0_usize;

    while i < len {
        let b = bytes[i];
        if b == 0x1B {
            i += 1;
            if i >= len {
                break;
            }
            match bytes[i] {
                b'[' => {
                    // CSI: ESC [ <params>* <interm>* <final 0x40..=0x7E>
                    i += 1;
                    let param_start = i;
                    let mut param_end = i;
                    let mut final_byte = None;
                    while i < len {
                        let c = bytes[i];
                        if (0x40..=0x7E).contains(&c) {
                            param_end = i;
                            final_byte = Some(c);
                            i += 1;
                            break;
                        }
                        i = advance_utf8_char(input, i);
                    }
                    if final_byte == Some(b'm')
                        && param_start <= param_end
                        && input.is_char_boundary(param_start)
                        && input.is_char_boundary(param_end)
                    {
                        apply_ansi_sgr(&mut style, &input[param_start..param_end]);
                    }
                }
                b']' => {
                    // OSC: ESC ] ... (BEL | ESC \)
                    i += 1;
                    while i < len {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1B && bytes.get(i + 1) == Some(&b'\\') {
                            i += 2;
                            break;
                        }
                        i = advance_utf8_char(input, i);
                    }
                }
                b'P' | b'X' | b'^' | b'_' => {
                    // DCS / SOS / PM / APC string terminated by ST (ESC \)
                    i += 1;
                    while i < len {
                        if bytes[i] == 0x1B && bytes.get(i + 1) == Some(&b'\\') {
                            i += 2;
                            break;
                        }
                        i = advance_utf8_char(input, i);
                    }
                }
                b'(' | b')' | b'*' | b'+' => {
                    // Character set selection (ESC ( B); advance by full UTF-8 char.
                    i += 1;
                    i = advance_utf8_char(input, i);
                }
                _ => {
                    // Single-character ESC sequence; advance by full UTF-8 char if non-ASCII.
                    i = advance_utf8_char(input, i);
                }
            }
            continue;
        }
        if b == b'\r' {
            if bytes.get(i + 1) == Some(&b'\n') {
                lines.push(Vec::new());
                i += 2;
            } else {
                // Carriage return overwrite (e.g. tqdm progress bars): clear current line.
                if let Some(line) = lines.last_mut() {
                    line.clear();
                }
                i += 1;
            }
            continue;
        }
        if b == b'\n' {
            lines.push(Vec::new());
            i += 1;
            continue;
        }
        let run_start = i;
        while i < len {
            let c = bytes[i];
            if c == 0x1B || c == b'\r' || c == b'\n' {
                break;
            }
            i = advance_utf8_char(input, i);
        }
        if i > run_start {
            push_ansi_span(&mut lines, &input[run_start..i], style);
        }
    }

    let mut plain = String::with_capacity(len);
    for (li, line) in lines.iter().enumerate() {
        if li > 0 {
            plain.push('\n');
        }
        for span in line {
            plain.push_str(&span.text);
        }
    }
    (plain, lines)
}

pub(super) fn trim_trailing_empty_ansi_lines(lines: &[Vec<AnsiSpan>]) -> &[Vec<AnsiSpan>] {
    let mut end = lines.len();
    while end > 0 && lines[end - 1].iter().all(|s| s.text.is_empty()) {
        end -= 1;
    }
    &lines[..end]
}

fn ansi_fg_color(
    style: AnsiStyle,
    default_fg: Color32,
    bg: Color32,
    p: theme::Palette,
    dark: bool,
) -> Color32 {
    let base = match style.fg {
        AnsiColor::Default => default_fg,
        AnsiColor::Black => {
            if dark {
                p.ink(Color32::from_rgb(138, 142, 150))
            } else {
                p.ink(Color32::from_rgb(28, 30, 27))
            }
        }
        AnsiColor::Red => p.ink(p.coral),
        AnsiColor::Green => p.ink(p.green),
        AnsiColor::Yellow => p.ink(p.amber),
        AnsiColor::Blue => p.ink(p.blue),
        AnsiColor::Magenta => p.ink(p.purple),
        AnsiColor::Cyan => p.ink(p.teal),
        AnsiColor::White => {
            if dark {
                p.ink(Color32::from_rgb(228, 226, 220))
            } else {
                p.ink(Color32::from_rgb(64, 66, 62))
            }
        }
        AnsiColor::BrightBlack => p.ink(p.muted),
        AnsiColor::BrightRed => p.ink(if dark {
            Color32::from_rgb(252, 134, 128)
        } else {
            Color32::from_rgb(196, 42, 42)
        }),
        AnsiColor::BrightGreen => p.ink(if dark {
            Color32::from_rgb(126, 220, 166)
        } else {
            Color32::from_rgb(20, 128, 68)
        }),
        AnsiColor::BrightYellow => p.ink(if dark {
            Color32::from_rgb(248, 206, 110)
        } else {
            Color32::from_rgb(154, 92, 8)
        }),
        AnsiColor::BrightBlue => p.ink(if dark {
            Color32::from_rgb(148, 194, 250)
        } else {
            Color32::from_rgb(32, 92, 184)
        }),
        AnsiColor::BrightMagenta => p.ink(if dark {
            Color32::from_rgb(214, 164, 244)
        } else {
            Color32::from_rgb(136, 54, 170)
        }),
        AnsiColor::BrightCyan => p.ink(if dark {
            Color32::from_rgb(118, 222, 214)
        } else {
            Color32::from_rgb(14, 120, 118)
        }),
        AnsiColor::BrightWhite => {
            if dark {
                p.ink(Color32::from_rgb(252, 250, 245))
            } else {
                p.ink(Color32::from_rgb(14, 15, 12))
            }
        }
    };
    let adjusted = if style.bold {
        let peak = if dark {
            Color32::from_rgb(255, 253, 248)
        } else {
            Color32::from_rgb(12, 13, 10)
        };
        base.lerp_to_gamma(
            peak,
            if style.fg == AnsiColor::Default {
                0.45_f32
            } else {
                0.16_f32
            },
        )
    } else if style.dim {
        base.lerp_to_gamma(
            p.muted,
            if style.fg == AnsiColor::Default {
                0.70_f32
            } else {
                0.42_f32
            },
        )
    } else {
        base
    };
    p.ink_on(adjusted, bg)
}

pub(super) fn append_ansi_span_with_query(
    job: &mut egui::text::LayoutJob,
    text: &str,
    base_fmt: egui::TextFormat,
    q_lower: &str,
    p: theme::Palette,
    dark: bool,
) {
    if q_lower.is_empty() || text.is_empty() {
        job.append(text, 0.0_f32, base_fmt);
        return;
    }
    let spans = find_matches_ci(text, q_lower);
    if spans.is_empty() {
        job.append(text, 0.0_f32, base_fmt);
        return;
    }
    let hl_bg = if dark {
        Color32::from_rgb(112, 84, 42)
    } else {
        Color32::from_rgb(248, 224, 152)
    };
    let hl_fg = if dark {
        p.ink_on(Color32::from_rgb(255, 249, 238), hl_bg)
    } else {
        p.ink_on(p.text, hl_bg)
    };
    let mut cursor = 0_usize;
    for (s, e) in spans {
        if s > cursor {
            job.append(&text[cursor..s], 0.0_f32, base_fmt.clone());
        }
        let mut hl_fmt = base_fmt.clone();
        hl_fmt.background = hl_bg;
        hl_fmt.color = hl_fg;
        hl_fmt.expand_bg = hl_fmt.expand_bg.max(1.5_f32);
        job.append(&text[s..e], 0.0_f32, hl_fmt);
        cursor = e;
    }
    if cursor < text.len() {
        job.append(&text[cursor..], 0.0_f32, base_fmt);
    }
}

pub(super) fn build_ansi_layout_job(
    lines: &[Vec<AnsiSpan>],
    font_size: f32,
    default_fg: Color32,
    bg_fill: Color32,
    q_lower: &str,
    p: theme::Palette,
    dark: bool,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = f32::INFINITY;
    let nl_fmt = egui::TextFormat {
        font_id: FontId::monospace(font_size),
        color: default_fg,
        ..Default::default()
    };
    for (li, line) in lines.iter().enumerate() {
        if li > 0 {
            job.append("\n", 0.0_f32, nl_fmt.clone());
        }
        for span in line {
            if span.text.is_empty() {
                continue;
            }
            let color = ansi_fg_color(span.style, default_fg, bg_fill, p, dark);
            let font_id = if span.style.bold {
                FontId::new(font_size, theme::font_mono_bold())
            } else {
                FontId::monospace(font_size)
            };
            let fmt = egui::TextFormat {
                font_id,
                extra_letter_spacing: 0.0_f32,
                color,
                ..Default::default()
            };
            append_ansi_span_with_query(&mut job, &span.text, fmt, q_lower, p, dark);
        }
    }
    job
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_raster_rejects_mismatched_format_without_guessing() {
        // Minimal GIF89a 1x1 image encoded as base64, declared as PNG:
        // must fail because explicit format allowlist cannot be bypassed by sniffing.
        let gif_1x1_b64 = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";
        let res = decode_raster_image_pixels(gif_1x1_b64, image::ImageFormat::Png);
        assert!(res.is_err(), "GIF bytes declared as PNG must be rejected");
        let ok = decode_raster_image_pixels(gif_1x1_b64, image::ImageFormat::Gif);
        assert!(ok.is_ok(), "GIF bytes declared as GIF must decode");
    }

    #[test]
    fn decode_svg_and_base64_enforce_caps_before_decoding() {
        let huge_svg = format!("<svg>{}</svg>", "a".repeat(MAX_SVG_BYTES + 16));
        assert!(decode_svg_image_pixels(&huge_svg).is_err());

        let huge_b64 = "A".repeat(MAX_IMAGE_BYTES * 2);
        assert!(decode_base64_payload(&huge_b64, MAX_IMAGE_BYTES).is_err());
    }
}
