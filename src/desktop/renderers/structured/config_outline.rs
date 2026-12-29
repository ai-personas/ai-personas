//! Searchable section/key-value outline for YAML/TOML/INI/CFG/CONF/ENV and violation cards
//! for KiCad DRC/ERC `.rpt` reports.

use super::common::{
    chip_pill, compact_action_button, compact_seg_button, compact_tinted_seg_button,
    contains_ascii_ignore_case, contains_ignore_case, copy_with_toast, counted, format_count,
    hairline_bar_28, highlighted_job, lazy_hover_text, lower_basename, single_line_excerpt,
    MAX_STRUCTURED_BYTES,
};
use super::kicad_report::{parse_kicad_report, KicadReport, KicadReportCache, ViolationSeverity};
use crate::desktop::renderers::{
    chrome_kit, shell, FileProbe, FileRenderer, MetadataChip, RenderInput, RenderProfile,
    RenderedView, RendererDescriptor, RendererGroup, ShellAction, ViewCapabilities, ViewCommand,
};
use crate::desktop::{design, theme};
use eframe::egui::{self, Align, Color32, FontId, Pos2, Rect, RichText, Stroke, Ui};
use std::collections::HashMap;

pub struct ConfigOutlineRenderer {
    descriptor: RendererDescriptor,
}

impl ConfigOutlineRenderer {
    pub fn new() -> Self {
        Self {
            descriptor: RendererDescriptor::builtin(
                "builtin.config_outline",
                "Outline",
                RendererGroup::Structured,
                85,
                Some(MAX_STRUCTURED_BYTES),
                true,
                "Searchable section/key-value outline for YAML/TOML/INI/ENV and violation cards for KiCad DRC/ERC reports",
            ),
        }
    }
}

impl Default for ConfigOutlineRenderer {
    fn default() -> Self {
        Self::new()
    }
}

impl FileRenderer for ConfigOutlineRenderer {
    fn descriptor(&self) -> &RendererDescriptor {
        &self.descriptor
    }

    fn score(&self, probe: &FileProbe, _profile: RenderProfile) -> Option<i16> {
        if !probe.is_text {
            return None;
        }
        let ext = probe.ext.as_str();
        let fmt = probe.format_id.as_str();
        let name = lower_basename(probe);
        if matches!(
            ext,
            "yaml" | "yml" | "toml" | "ini" | "cfg" | "conf" | "env" | "rpt"
        ) || matches!(
            fmt,
            "yaml" | "yml" | "toml" | "ini" | "cfg" | "conf" | "env" | "dotenv" | "rpt"
                | "kicad_drc" | "kicad_erc" | "kicad_rpt"
        ) || name == ".env"
            || name.starts_with(".env.")
        {
            return Some(85);
        }
        None
    }

    fn render(&self, input: &RenderInput) -> Result<Box<dyn RenderedView>, String> {
        let (text, truncated) = input.read_text_capped(MAX_STRUCTURED_BYTES)?;
        let ext = input.probe.ext.as_str();
        let fmt = input.probe.format_id.as_str();
        let name = lower_basename(&input.probe);

        if ext == "rpt" || matches!(fmt, "rpt" | "kicad_drc" | "kicad_erc" | "kicad_rpt") {
            if let Some(report) = parse_kicad_report(&text) {
                return Ok(Box::new(ConfigOutlineView::from_kicad_report(
                    report, truncated,
                )));
            }
            let sections = parse_ini_like(&text, "Report");
            return Ok(Box::new(ConfigOutlineView::from_sections(
                sections, "RPT", truncated,
            )));
        }

        let (format_badge, sections) = if matches!(ext, "yaml" | "yml") || matches!(fmt, "yaml" | "yml")
        {
            ("YAML", parse_yaml_outline(&text))
        } else if ext == "toml" || fmt == "toml" {
            ("TOML", parse_toml_outline(&text))
        } else if ext == "env" || fmt == "env" || fmt == "dotenv" || name == ".env" || name.starts_with(".env.") {
            ("ENV", parse_env_outline(&text))
        } else {
            ("INI", parse_ini_like(&text, "General"))
        };

        Ok(Box::new(ConfigOutlineView::from_sections(
            sections,
            format_badge,
            truncated,
        )))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ConfigValKind {
    String,
    Number,
    Bool,
    Null,
    List,
    InlineMap,
}

impl ConfigValKind {
    fn tag(self) -> &'static str {
        match self {
            Self::String => "str",
            Self::Number => "num",
            Self::Bool => "bool",
            Self::Null => "null",
            Self::List => "list",
            Self::InlineMap => "map",
        }
    }
}

fn classify_config_value(raw: &str) -> ConfigValKind {
    let s = raw.trim();
    if s.is_empty() || matches!(s, "null" | "~" | "None" | "NULL") {
        ConfigValKind::Null
    } else if matches!(s, "true" | "false" | "True" | "False" | "yes" | "no" | "on" | "off") {
        ConfigValKind::Bool
    } else if s.starts_with('[') && s.ends_with(']') {
        ConfigValKind::List
    } else if s.starts_with('{') && s.ends_with('}') {
        ConfigValKind::InlineMap
    } else if s.replace('_', "").parse::<f64>().is_ok() {
        ConfigValKind::Number
    } else {
        ConfigValKind::String
    }
}

fn strip_inline_comment<'a>(s: &'a str, comment_chars: &[char]) -> &'a str {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double && ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if !in_single && !in_double && comment_chars.contains(&ch) {
            return s[..idx].trim_end();
        }
    }
    s.trim_end()
}

fn unquote_scalar(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2
        && ((t.starts_with('"') && t.ends_with('"')) || (t.starts_with('\'') && t.ends_with('\'')))
    {
        t[1..t.len() - 1].to_owned()
    } else {
        t.to_owned()
    }
}

struct ConfigEntry {
    key: String,
    value: String,
    kind: ConfigValKind,
    line: usize,
    is_secret: bool,
}

impl ConfigEntry {
    fn new(key: String, value: String, kind: ConfigValKind, line: usize) -> Self {
        let is_secret = is_secret_key(&key);
        Self {
            key,
            value,
            kind,
            line,
            is_secret,
        }
    }
}

struct ConfigSection {
    title: String,
    line: usize,
    entries: Vec<ConfigEntry>,
}

fn parse_toml_outline(text: &str) -> Vec<ConfigSection> {
    let mut sections: Vec<ConfigSection> = Vec::new();
    let mut current = ConfigSection {
        title: "Root".to_owned(),
        line: 1,
        entries: Vec::new(),
    };
    let mut array_counts: HashMap<String, usize> = HashMap::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0_usize;
    while i < lines.len() {
        let line_no = i + 1;
        let raw = lines[i].trim();
        i += 1;
        if raw.is_empty() || raw.starts_with('#') {
            continue;
        }
        let cleaned = strip_inline_comment(raw, &['#']).trim();
        if cleaned.is_empty() {
            continue;
        }
        if cleaned.starts_with("[[") && cleaned.ends_with("]]") && cleaned.len() > 4 {
            if !current.entries.is_empty() || current.title != "Root" {
                sections.push(current);
            }
            let base = cleaned[2..cleaned.len() - 2].trim().to_owned();
            let ord = array_counts.entry(base.clone()).or_insert(0);
            *ord += 1;
            current = ConfigSection {
                title: format!("{base} #{ord}"),
                line: line_no,
                entries: Vec::new(),
            };
            continue;
        }
        if cleaned.starts_with('[') && cleaned.ends_with(']') && cleaned.len() > 2 {
            if !current.entries.is_empty() || current.title != "Root" {
                sections.push(current);
            }
            current = ConfigSection {
                title: cleaned[1..cleaned.len() - 1].trim().to_owned(),
                line: line_no,
                entries: Vec::new(),
            };
            continue;
        }
        if let Some((k, v)) = cleaned.split_once('=') {
            let key = unquote_scalar(k);
            let mut val = v.trim().to_owned();
            // Gather multiline array or triple-quoted string continuations cleanly.
            if val.starts_with('[') && !val.ends_with(']') {
                let mut depth = bracket_balance(&val);
                while depth > 0 && i < lines.len() {
                    let next = strip_inline_comment(lines[i].trim(), &['#']).trim();
                    if !next.is_empty() {
                        val.push(' ');
                        val.push_str(next);
                        depth += bracket_balance(next);
                    }
                    i += 1;
                }
            } else if val
                .strip_prefix("\"\"\"")
                .is_some_and(|rest| !rest.contains("\"\"\""))
                || val
                    .strip_prefix("'''")
                    .is_some_and(|rest| !rest.contains("'''"))
            {
                let delim = if val.starts_with("\"\"\"") { "\"\"\"" } else { "'''" };
                while i < lines.len() {
                    let next = lines[i];
                    i += 1;
                    val.push('\n');
                    val.push_str(next);
                    if next.contains(delim) {
                        break;
                    }
                }
            }
            let kind = classify_config_value(&val);
            let display_val = if kind == ConfigValKind::String {
                unquote_scalar(&val)
            } else {
                val
            };
            current.entries.push(ConfigEntry::new(key, display_val, kind, line_no));
        }
    }
    if !current.entries.is_empty() || sections.is_empty() {
        sections.push(current);
    }
    sections
}

fn bracket_balance(s: &str) -> isize {
    let mut bal = 0_isize;
    let mut in_single = false;
    let mut in_double = false;
    for ch in s.chars() {
        if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '"' && !in_single {
            in_double = !in_double;
        } else if !in_single && !in_double {
            match ch {
                '[' => bal += 1,
                ']' => bal -= 1,
                _ => {}
            }
        }
    }
    bal
}

fn parse_ini_like(text: &str, default_title: &str) -> Vec<ConfigSection> {
    let mut sections: Vec<ConfigSection> = Vec::new();
    let mut current = ConfigSection {
        title: default_title.to_owned(),
        line: 1,
        entries: Vec::new(),
    };
    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() > 2 {
            if !current.entries.is_empty() || current.title != default_title {
                sections.push(current);
            }
            current = ConfigSection {
                title: trimmed[1..trimmed.len() - 1].trim().to_owned(),
                line: line_no,
                entries: Vec::new(),
            };
            continue;
        }
        let cleaned = strip_inline_comment(trimmed, &['#', ';']).trim();
        let split = cleaned.split_once('=').or_else(|| cleaned.split_once(':'));
        if let Some((k, v)) = split {
            let key = k.trim().to_owned();
            let val_raw = v.trim();
            let kind = classify_config_value(val_raw);
            let value = if kind == ConfigValKind::String {
                unquote_scalar(val_raw)
            } else {
                val_raw.to_owned()
            };
            current.entries.push(ConfigEntry::new(key, value, kind, line_no));
        }
    }
    if !current.entries.is_empty() || sections.is_empty() {
        sections.push(current);
    }
    sections
}

fn parse_env_outline(text: &str) -> Vec<ConfigSection> {
    let mut entries = Vec::new();
    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let body = trimmed.strip_prefix("export ").unwrap_or(trimmed).trim();
        if let Some((k, v)) = body.split_once('=') {
            let key = k.trim().to_owned();
            let cleaned = strip_inline_comment(v.trim(), &['#']).trim();
            let kind = classify_config_value(cleaned);
            let value = if kind == ConfigValKind::String {
                unquote_scalar(cleaned)
            } else {
                cleaned.to_owned()
            };
            entries.push(ConfigEntry::new(key, value, kind, line_no));
        }
    }
    vec![ConfigSection {
        title: "Environment".to_owned(),
        line: 1,
        entries,
    }]
}

fn parse_yaml_outline(text: &str) -> Vec<ConfigSection> {
    let mut sections: Vec<ConfigSection> = Vec::new();
    let mut root_section = ConfigSection {
        title: "Root".to_owned(),
        line: 1,
        entries: Vec::new(),
    };
    let mut current: Option<ConfigSection> = None;
    let mut key_stack: Vec<(usize, String)> = Vec::new();
    let mut list_counters: HashMap<usize, usize> = HashMap::new();
    let mut doc_index = 1_usize;

    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0_usize;
    while i < lines.len() {
        let line_no = i + 1;
        let raw = lines[i];
        i += 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed == "---" || trimmed == "..." {
            if let Some(sec) = current.take() {
                sections.push(sec);
            }
            key_stack.clear();
            list_counters.clear();
            if trimmed == "---" && (!sections.is_empty() || !root_section.entries.is_empty()) {
                doc_index += 1;
                current = Some(ConfigSection {
                    title: format!("Document #{doc_index}"),
                    line: line_no,
                    entries: Vec::new(),
                });
            }
            continue;
        }

        let indent = raw.bytes().take_while(|&b| b == b' ' || b == b'\t').count();
        let cleaned = strip_inline_comment(trimmed, &['#']).trim();
        if cleaned.is_empty() {
            continue;
        }

        // Sequence item `- ...`
        if let Some(rest) = cleaned.strip_prefix("- ").or_else(|| (cleaned == "-").then_some("")) {
            while key_stack.last().is_some_and(|(ind, _)| *ind >= indent) {
                key_stack.pop();
            }
            let ord = list_counters.entry(indent).or_insert(0);
            let idx_label = format!("[{}]", *ord);
            *ord += 1;
            let rest = rest.trim();
            if rest.is_empty() {
                key_stack.push((indent, idx_label));
                continue;
            }
            if let Some((k, v)) = split_yaml_kv(rest) {
                let item_prefix = join_yaml_path(&key_stack, &idx_label);
                key_stack.push((indent, idx_label));
                let full_key = format!("{item_prefix}.{}", unquote_scalar(k));
                let val_trimmed = v.trim();
                let target = current.as_mut().unwrap_or(&mut root_section);
                if val_trimmed.is_empty() {
                    key_stack.push((indent + 2, unquote_scalar(k)));
                } else {
                    let (val_str, kind) = consume_yaml_value(val_trimmed, indent, &lines, &mut i);
                    target
                        .entries
                        .push(ConfigEntry::new(full_key, val_str, kind, line_no));
                }
            } else {
                let full_key = join_yaml_path(&key_stack, &idx_label);
                let (val_str, kind) = consume_yaml_value(rest, indent, &lines, &mut i);
                let target = current.as_mut().unwrap_or(&mut root_section);
                target
                    .entries
                    .push(ConfigEntry::new(full_key, val_str, kind, line_no));
            }
            continue;
        }

        list_counters.retain(|&k, _| k < indent);
        while key_stack.last().is_some_and(|(ind, _)| *ind >= indent) {
            key_stack.pop();
        }

        if let Some((k, v)) = split_yaml_kv(cleaned) {
            let key_clean = unquote_scalar(k);
            let val_trimmed = v.trim();
            if indent == 0 && val_trimmed.is_empty() {
                // Top-level YAML section header!
                if let Some(sec) = current.take() {
                    sections.push(sec);
                }
                current = Some(ConfigSection {
                    title: key_clean,
                    line: line_no,
                    entries: Vec::new(),
                });
                key_stack.clear();
                list_counters.clear();
            } else if val_trimmed.is_empty() {
                key_stack.push((indent, key_clean));
            } else {
                let full_key = if indent == 0 {
                    if let Some(sec) = current.take() {
                        sections.push(sec);
                    }
                    key_clean
                } else {
                    join_yaml_path(&key_stack, &key_clean)
                };
                let (val_str, kind) = consume_yaml_value(val_trimmed, indent, &lines, &mut i);
                let target = if indent == 0 {
                    &mut root_section
                } else {
                    current.as_mut().unwrap_or(&mut root_section)
                };
                target
                    .entries
                    .push(ConfigEntry::new(full_key, val_str, kind, line_no));
            }
        }
    }

    if let Some(sec) = current {
        sections.push(sec);
    }
    if !root_section.entries.is_empty() {
        sections.insert(0, root_section);
    }
    if sections.is_empty() {
        sections.push(ConfigSection {
            title: "Document".to_owned(),
            line: 1,
            entries: Vec::new(),
        });
    }
    sections
}

fn split_yaml_kv(s: &str) -> Option<(&str, &str)> {
    let mut in_single = false;
    let mut in_double = false;
    let bytes = s.as_bytes();
    for (idx, ch) in s.char_indices() {
        if ch == '\'' && !in_double {
            in_single = !in_single;
        } else if ch == '"' && !in_single {
            in_double = !in_double;
        } else if !in_single && !in_double && ch == ':' {
            let next = bytes.get(idx + 1).copied();
            if next.is_none() || matches!(next, Some(b' ' | b'\t')) {
                return Some((&s[..idx], s.get(idx + 1..).unwrap_or("")));
            }
        }
    }
    None
}

fn join_yaml_path(stack: &[(usize, String)], leaf: &str) -> String {
    if stack.is_empty() {
        return leaf.to_owned();
    }
    let mut out = String::new();
    for (_, seg) in stack {
        if !out.is_empty() && !seg.starts_with('[') {
            out.push('.');
        }
        out.push_str(seg);
    }
    if !leaf.starts_with('[') {
        out.push('.');
    }
    out.push_str(leaf);
    out
}

fn consume_yaml_value(
    val_trimmed: &str,
    parent_indent: usize,
    lines: &[&str],
    cursor: &mut usize,
) -> (String, ConfigValKind) {
    if matches!(val_trimmed, "|" | "|-" | "|+" | ">" | ">-" | ">+") {
        let mut block = Vec::new();
        while *cursor < lines.len() {
            let next_raw = lines[*cursor];
            let next_trim = next_raw.trim();
            if next_trim.is_empty() {
                block.push(String::new());
                *cursor += 1;
                continue;
            }
            let next_indent = next_raw.bytes().take_while(|&b| b == b' ' || b == b'\t').count();
            if next_indent <= parent_indent {
                break;
            }
            block.push(next_trim.to_owned());
            *cursor += 1;
        }
        let joined = block.join(if val_trimmed.starts_with('>') { " " } else { "\n" });
        return (joined.trim().to_owned(), ConfigValKind::String);
    }
    let kind = classify_config_value(val_trimmed);
    let val = if kind == ConfigValKind::String {
        unquote_scalar(val_trimmed)
    } else {
        val_trimmed.to_owned()
    };
    (val, kind)
}

fn is_secret_key(key: &str) -> bool {
    contains_ascii_ignore_case(key, "secret")
        || contains_ascii_ignore_case(key, "token")
        || contains_ascii_ignore_case(key, "password")
        || contains_ascii_ignore_case(key, "passwd")
        || contains_ascii_ignore_case(key, "api_key")
        || contains_ascii_ignore_case(key, "private_key")
        || contains_ascii_ignore_case(key, "credential")
}

struct FilteredSection {
    sec_idx: usize,
    /// `None` means all entries in `sections[sec_idx]` are visible.
    entry_indices: Option<Vec<usize>>,
    visible_count: usize,
}

struct SectionsCache {
    has_secrets: bool,
    section_open: Vec<bool>,
    section_synced_epoch: Vec<u64>,
    sync_epoch: u64,
    filter_force_open: bool,
    was_filtering: bool,
    filtered: Vec<FilteredSection>,
    filtered_match_count: usize,
    heights: Vec<f32>,
    prefix_y: Vec<f32>,
    closed_card_h: f32,
    empty_card_h: f32,
    open_overhead_h: f32,
    entry_stride: f32,
    closed_calibrated: bool,
    empty_calibrated: bool,
    open_calibrated: bool,
    stride_calibrated: bool,
    measured_width: f32,
    prefix_dirty: bool,
}

impl SectionsCache {
    fn new(sections: &[ConfigSection]) -> Self {
        let has_secrets = sections
            .iter()
            .any(|sec| sec.entries.iter().any(|e| e.is_secret));
        let section_open = (0..sections.len()).map(|i| i < 8).collect();
        let section_synced_epoch = vec![0_u64; sections.len()];
        let mut cache = Self {
            has_secrets,
            section_open,
            section_synced_epoch,
            sync_epoch: 0,
            filter_force_open: true,
            was_filtering: false,
            filtered: Vec::with_capacity(sections.len()),
            filtered_match_count: 0,
            heights: Vec::new(),
            prefix_y: Vec::new(),
            closed_card_h: 40.0_f32,
            empty_card_h: 58.0_f32,
            open_overhead_h: 44.0_f32,
            entry_stride: 25.0_f32,
            closed_calibrated: false,
            empty_calibrated: false,
            open_calibrated: false,
            stride_calibrated: false,
            measured_width: 0.0_f32,
            prefix_dirty: true,
        };
        cache.rebuild_filter(sections, "");
        cache
    }

    fn estimate_section_height(&self, is_open: bool, visible_count: usize) -> f32 {
        if !is_open {
            self.closed_card_h
        } else if visible_count == 0 {
            self.empty_card_h
        } else {
            self.open_overhead_h + (visible_count as f32) * self.entry_stride
        }
    }

    fn rebuild_filter(&mut self, sections: &[ConfigSection], needle_lower: &str) {
        let filtering = !needle_lower.is_empty();
        if filtering && !self.was_filtering {
            self.filter_force_open = true;
        } else if !filtering && self.was_filtering {
            self.sync_epoch = self.sync_epoch.wrapping_add(1);
        }
        self.was_filtering = filtering;

        self.filtered.clear();
        self.filtered_match_count = 0;

        if !filtering {
            for (sec_idx, sec) in sections.iter().enumerate() {
                self.filtered.push(FilteredSection {
                    sec_idx,
                    entry_indices: None,
                    visible_count: sec.entries.len(),
                });
            }
        } else {
            for (sec_idx, sec) in sections.iter().enumerate() {
                if contains_ignore_case(&sec.title, needle_lower) {
                    self.filtered_match_count += sec.entries.len().max(1);
                    self.filtered.push(FilteredSection {
                        sec_idx,
                        entry_indices: None,
                        visible_count: sec.entries.len(),
                    });
                } else {
                    let mut indices: Vec<usize> = Vec::new();
                    for (entry_idx, e) in sec.entries.iter().enumerate() {
                        if contains_ignore_case(&e.key, needle_lower)
                            || contains_ignore_case(&e.value, needle_lower)
                        {
                            indices.push(entry_idx);
                        }
                    }
                    if !indices.is_empty() {
                        let visible_count = indices.len();
                        self.filtered_match_count += visible_count;
                        self.filtered.push(FilteredSection {
                            sec_idx,
                            entry_indices: Some(indices),
                            visible_count,
                        });
                    }
                }
            }
        }
        self.heights.clear();
        self.prefix_dirty = true;
    }

    fn ensure_layout(&mut self, avail_w: f32, filtering: bool) {
        if (avail_w - self.measured_width).abs() > 1.0_f32 {
            self.measured_width = avail_w;
            self.closed_calibrated = false;
            self.empty_calibrated = false;
            self.open_calibrated = false;
            self.heights.clear();
            self.prefix_dirty = true;
        }
        if self.heights.len() != self.filtered.len() {
            self.heights.clear();
            self.heights.reserve(self.filtered.len());
            for fs in &self.filtered {
                let is_open = if filtering {
                    self.filter_force_open
                } else {
                    self.section_open[fs.sec_idx]
                };
                self.heights
                    .push(self.estimate_section_height(is_open, fs.visible_count));
            }
            self.prefix_dirty = true;
        }
        if self.prefix_dirty || self.prefix_y.len() != self.filtered.len() + 1 {
            self.prefix_y.clear();
            self.prefix_y.reserve(self.filtered.len() + 1);
            let mut acc = 0.0_f32;
            self.prefix_y.push(acc);
            for &h in &self.heights {
                acc += h;
                self.prefix_y.push(acc);
            }
            self.prefix_dirty = false;
        }
    }
}

enum OutlineBody {
    Sections {
        sections: Vec<ConfigSection>,
        cache: SectionsCache,
    },
    KicadReport {
        report: KicadReport,
        cache: KicadReportCache,
    },
}

struct ConfigOutlineView {
    body: OutlineBody,
    truncated: bool,
    search: String,
    needle_lower: String,
    severity_filter: Option<ViolationSeverity>,
    mask_secrets: bool,
    hosted_chrome: bool,
    active_match: usize,
    pending_scroll_to_match: bool,
    cached_chips: Vec<MetadataChip>,
}

impl ConfigOutlineView {
    fn from_kicad_report(report: KicadReport, truncated: bool) -> Self {
        let mut chips = Vec::new();
        chips.push(MetadataChip::plain(report.kind.clone()));
        if !report.target.is_empty() {
            chips.push(MetadataChip::plain(report.target.clone()));
        }
        if !report.created.is_empty() {
            chips.push(MetadataChip::plain(report.created.clone()));
        }
        if report.errors > 0 {
            chips.push(MetadataChip::tinted(
                counted(report.errors, "error", "errors"),
                theme::ACCENT,
            ));
        }
        if report.warnings > 0 {
            chips.push(MetadataChip::plain(counted(
                report.warnings,
                "warning",
                "warnings",
            )));
        }
        if report.unconnected > 0 {
            chips.push(MetadataChip::tinted(
                format!("{} unconnected", format_count(report.unconnected)),
                theme::BLUE,
            ));
        }
        let amber_tone = Color32::from_rgb(232, 178, 94);
        let unverified = truncated || !report.saw_end_of_report || report.parse_mismatch;
        if report.violations.is_empty() && !unverified {
            chips.push(MetadataChip::plain("0 violations listed in report"));
        }
        if report.parse_mismatch {
            chips.push(MetadataChip::tinted(
                format!(
                    "Declared {} / parsed {}",
                    format_count(report.declared_total.unwrap_or(0)),
                    format_count(report.violations.len())
                ),
                amber_tone,
            ));
        }
        if !report.saw_end_of_report {
            chips.push(MetadataChip::tinted("Missing end-of-report marker", amber_tone));
        }
        if truncated {
            chips.push(MetadataChip::tinted("Truncated at 24 MiB", amber_tone));
        }
        let cache = KicadReportCache::new(&report);
        Self {
            body: OutlineBody::KicadReport { report, cache },
            truncated,
            search: String::new(),
            needle_lower: String::new(),
            severity_filter: None,
            mask_secrets: false,
            hosted_chrome: false,
            active_match: 0,
            pending_scroll_to_match: false,
            cached_chips: chips,
        }
    }

    fn from_sections(
        sections: Vec<ConfigSection>,
        format_badge: &'static str,
        truncated: bool,
    ) -> Self {
        let total_entries: usize = sections.iter().map(|s| s.entries.len()).sum();
        let mut chips = vec![
            MetadataChip::plain(format_badge),
            MetadataChip::plain(counted(sections.len(), "section", "sections")),
            MetadataChip::plain(counted(total_entries, "entry", "entries")),
        ];
        if truncated {
            chips.push(MetadataChip::tinted(
                "Truncated at 24 MiB",
                Color32::from_rgb(232, 178, 94),
            ));
        }
        let cache = SectionsCache::new(&sections);
        Self {
            body: OutlineBody::Sections { sections, cache },
            truncated,
            search: String::new(),
            needle_lower: String::new(),
            severity_filter: None,
            mask_secrets: false,
            hosted_chrome: false,
            active_match: 0,
            pending_scroll_to_match: false,
            cached_chips: chips,
        }
    }

    fn kicad_integrity_warning(rep: &KicadReport, truncated: bool) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        if truncated {
            parts.push("report truncated at 24 MiB limit".to_owned());
        }
        if rep.parse_mismatch {
            parts.push(format!(
                "header declares {} {} but {} parsed",
                format_count(rep.declared_total.unwrap_or(0)),
                if rep.declared_total == Some(1) {
                    "violation"
                } else {
                    "violations"
                },
                format_count(rep.violations.len()),
            ));
        }
        if !rep.saw_end_of_report {
            parts.push("no end-of-report marker found".to_owned());
        }
        if parts.is_empty() {
            None
        } else {
            Some(format!("Incomplete or unverified KiCad report: {}.", parts.join(" · ")))
        }
    }

    fn rebuild_filter(&mut self) {
        match &mut self.body {
            OutlineBody::KicadReport { report, cache } => {
                cache.rebuild_filter(report, self.severity_filter, &self.needle_lower);
            }
            OutlineBody::Sections { sections, cache } => {
                cache.rebuild_filter(sections, &self.needle_lower);
            }
        }
    }

    fn match_count(&self) -> usize {
        if self.needle_lower.is_empty() {
            return 0;
        }
        match &self.body {
            OutlineBody::KicadReport { cache, .. } => cache.filtered.len(),
            OutlineBody::Sections { cache, .. } => cache.filtered_match_count,
        }
    }

    fn copy_visible_text(&self) -> String {
        let mut out = String::new();
        match &self.body {
            OutlineBody::KicadReport { report, cache } => {
                if report.violations.is_empty() {
                    if let Some(warning) = Self::kicad_integrity_warning(report, self.truncated) {
                        return warning;
                    }
                    return "0 violations listed in report".to_owned();
                }
                for (i, &v_idx) in cache.filtered.iter().enumerate() {
                    let v = &report.violations[v_idx];
                    if i > 0 {
                        out.push('\n');
                    }
                    out.push_str(&format!(
                        "[{}] [{}] (L{}): {}",
                        v.severity.label(),
                        v.code,
                        v.line,
                        v.title
                    ));
                    if let Some(rule) = &v.rule {
                        out.push_str(&format!("\n  Rule: {rule}"));
                    }
                    for loc in &v.locations {
                        out.push_str(&format!("\n  {loc}"));
                    }
                }
            }
            OutlineBody::Sections { sections, cache } => {
                for (si, fs) in cache.filtered.iter().enumerate() {
                    let sec = &sections[fs.sec_idx];
                    if si > 0 {
                        out.push('\n');
                    }
                    out.push_str(&format!("[{}]\n", sec.title));
                    let entry_iter: Box<dyn Iterator<Item = usize> + '_> =
                        match fs.entry_indices.as_deref() {
                            Some(indices) => Box::new(indices.iter().copied()),
                            None => Box::new(0..sec.entries.len()),
                        };
                    for ei in entry_iter {
                        let e = &sec.entries[ei];
                        let val = if self.mask_secrets && e.is_secret {
                            "••••••••"
                        } else {
                            e.value.as_str()
                        };
                        out.push_str(&format!("{} = {}\n", e.key, val));
                    }
                }
            }
        }
        out
    }
}

impl RenderedView for ConfigOutlineView {
    fn renderer_id(&self) -> &str {
        "builtin.config_outline"
    }

    fn label(&self) -> &str {
        "Outline"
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
                if self.search != q {
                    self.search = q;
                    self.needle_lower = self.search.trim().to_lowercase();
                    self.active_match = 0;
                    self.pending_scroll_to_match = !self.needle_lower.is_empty();
                    self.rebuild_filter();
                }
            }
            ViewCommand::Copy => {
                ctx.copy_text(self.copy_visible_text());
            }
            ViewCommand::ResetZoom | ViewCommand::ToggleWrap => {}
        }
    }

    fn find_next(&mut self) {
        let total = self.match_count();
        if total == 0 {
            return;
        }
        self.active_match = (self.active_match + 1) % total;
        self.pending_scroll_to_match = true;
    }

    fn find_prev(&mut self) {
        let total = self.match_count();
        if total == 0 {
            return;
        }
        self.active_match = if self.active_match == 0 {
            total - 1
        } else {
            self.active_match - 1
        };
        self.pending_scroll_to_match = true;
    }

    fn find_status(&self) -> Option<(usize, usize)> {
        if self.needle_lower.is_empty() {
            return None;
        }
        let count = self.match_count();
        if count == 0 {
            Some((0, 0))
        } else {
            Some((self.active_match.min(count - 1) + 1, count))
        }
    }

    fn set_hosted_chrome(&mut self, hosted: bool) {
        self.hosted_chrome = hosted;
    }

    fn metadata_chips(&self) -> Vec<MetadataChip> {
        self.cached_chips.clone()
    }

    fn truncation_notice(&self) -> Option<String> {
        match &self.body {
            OutlineBody::KicadReport { report, .. } => {
                Self::kicad_integrity_warning(report, self.truncated)
            }
            OutlineBody::Sections { .. } => self.truncated.then(|| {
                "Outline preview truncated at 24 MiB — entries past the limit are omitted."
                    .to_owned()
            }),
        }
    }

    fn ui(&mut self, ui: &mut Ui, actions: &mut Vec<ShellAction>) {
        let dark = ui.visuals().dark_mode;
        let p = theme::palette(ui);

        match &mut self.body {
            OutlineBody::KicadReport {
                report: rep,
                cache,
            } => {
                let needle = self.needle_lower.as_str();
                let filtering = !needle.is_empty();
                let filtered_count = if filtering { cache.filtered.len() } else { 0 };
                let hosted = self.hosted_chrome;
                let mut next_sev = self.severity_filter;

                // ONE frameless 28px hairline bar with severity counts embedded in filter tabs
                // (suppressed completely on clean 0-violation reports).
                if !rep.violations.is_empty() {
                    hairline_bar_28(
                        ui,
                        |ui| {
                            if compact_seg_button(
                                ui,
                                &cache.all_label,
                                self.severity_filter.is_none(),
                                p,
                            )
                            .clicked()
                            {
                                next_sev = None;
                            }
                            design::divider_v(ui, 14.0_f32);
                            if compact_tinted_seg_button(
                                ui,
                                &cache.err_label,
                                self.severity_filter == Some(ViolationSeverity::Error),
                                theme::ACCENT,
                                p,
                            )
                            .clicked()
                            {
                                next_sev = Some(ViolationSeverity::Error);
                            }
                            if compact_tinted_seg_button(
                                ui,
                                &cache.warn_label,
                                self.severity_filter == Some(ViolationSeverity::Warning),
                                p.amber,
                                p,
                            )
                            .clicked()
                            {
                                next_sev = Some(ViolationSeverity::Warning);
                            }
                            if compact_tinted_seg_button(
                                ui,
                                &cache.unconn_label,
                                self.severity_filter == Some(ViolationSeverity::Unconnected),
                                theme::BLUE,
                                p,
                            )
                            .clicked()
                            {
                                next_sev = Some(ViolationSeverity::Unconnected);
                            }
                        },
                        |ui| {
                            if filtering && !hosted {
                                let stat_fg = if filtered_count > 0 {
                                    p.ink(p.accent)
                                } else {
                                    p.muted
                                };
                                chip_pill(
                                    ui,
                                    &counted(filtered_count, "match", "matches"),
                                    p.plinth,
                                    p.hairline,
                                    stat_fg,
                                );
                            }
                        },
                    );
                }

                if next_sev != self.severity_filter {
                    self.severity_filter = next_sev;
                    self.active_match = 0;
                    cache.rebuild_filter(rep, self.severity_filter, needle);
                }

                let truncated = self.truncated;
                let unverified = truncated || !rep.saw_end_of_report || rep.parse_mismatch;
                if !rep.violations.is_empty() && unverified && !shell::shell_truncation_banner_active(ui.ctx()) {
                    if let Some(msg) = Self::kicad_integrity_warning(rep, truncated) {
                        chrome_kit::amber_notice_banner(ui, &msg);
                    }
                }

                if rep.violations.is_empty() {
                    if unverified {
                        let title = if rep.parse_mismatch {
                            "Report Count Mismatch · 0 Violations Parsed"
                        } else if truncated {
                            "Truncated Report · 0 Violations Parsed"
                        } else {
                            "Incomplete Report · 0 Violations Parsed"
                        };
                        let detail = Self::kicad_integrity_warning(rep, truncated)
                            .unwrap_or_else(|| {
                                "Report could not be verified as complete; inspect the raw source to confirm."
                                    .to_owned()
                            });
                        let warn_card = egui::Frame::new()
                            .fill(p.panel)
                            .stroke(Stroke::new(1.0_f32, p.amber.gamma_multiply(0.65_f32)))
                            .corner_radius(6)
                            .inner_margin(egui::Margin::same(18))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width().max(1.0_f32));
                                ui.vertical_centered(|ui| {
                                    ui.label(
                                        design::semibold(title, theme::BODY_TEXT)
                                            .color(p.ink(p.amber)),
                                    );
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
                            warn_card.response.rect,
                            6.0_f32,
                            Some(p.amber),
                            p,
                            dark,
                        );
                    } else {
                        let pass = egui::Frame::new()
                            .fill(p.panel)
                            .stroke(Stroke::new(1.0_f32, p.border))
                            .corner_radius(6)
                            .inner_margin(egui::Margin::same(18))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width().max(1.0_f32));
                                ui.vertical_centered(|ui| {
                                    ui.label(
                                        design::semibold(
                                            "0 violations listed in report",
                                            theme::BODY_TEXT,
                                        )
                                        .color(p.text),
                                    );
                                    ui.label(
                                        RichText::new(
                                            "All declared report sections completed with 0 listed DRC/ERC items.",
                                        )
                                        .size(theme::SMALL_TEXT)
                                        .color(p.muted),
                                    );
                                });
                            });
                        design::specimen_card_chrome(
                            ui.painter(),
                            pass.response.rect,
                            6.0_f32,
                            None,
                            p,
                            dark,
                        );
                    }
                    return;
                }

                let active_pos = (filtering && !cache.filtered.is_empty())
                    .then(|| self.active_match.min(cache.filtered.len() - 1));
                let mut pending_scroll = self.pending_scroll_to_match;
                let mut copy_req: Option<(String, String)> = None;
                egui::ScrollArea::vertical()
                    .id_salt("kicad-rpt-violations")
                    .auto_shrink([false, false])
                    .show_viewport(ui, |ui, viewport| {
                        if cache.filtered.is_empty() {
                            pending_scroll = false;
                            ui.label(
                                RichText::new(
                                    "No violations match the current severity/search filter.",
                                )
                                .size(theme::SMALL_TEXT)
                                .color(p.muted),
                            );
                            return;
                        }
                        let avail_w = ui.available_width().max(120.0_f32);
                        let base_spacing_y = ui.spacing().item_spacing.y;
                        let card_gap = 5.0_f32 + base_spacing_y;
                        cache.ensure_layout(rep, avail_w, card_gap);

                        let total = cache.filtered.len();
                        let total_h = cache.prefix_y[total];
                        ui.set_height(total_h);

                        if pending_scroll {
                            pending_scroll = false;
                            if let Some(ap) = active_pos {
                                if ap < total {
                                    let content_top = ui.max_rect().top();
                                    let v_idx = cache.filtered[ap];
                                    let target_rect = Rect::from_min_size(
                                        Pos2::new(
                                            ui.max_rect().left(),
                                            content_top + cache.prefix_y[ap],
                                        ),
                                        egui::vec2(avail_w, cache.heights[v_idx]),
                                    );
                                    ui.scroll_to_rect(target_rect, Some(Align::Center));
                                }
                            }
                        }

                        let overscan = 160.0_f32;
                        let vis_top = (viewport.min.y - overscan).max(0.0_f32);
                        let vis_bot = (viewport.max.y + overscan).min(total_h);
                        let vis_start = cache.prefix_y[1..=total]
                            .partition_point(|&bot| bot <= vis_top)
                            .min(total);
                        let vis_end = cache.prefix_y[..total]
                            .partition_point(|&top| top < vis_bot)
                            .max(vis_start)
                            .min(total);

                        if vis_start >= vis_end {
                            return;
                        }

                        let content_top = ui.max_rect().top();
                        let y_min = content_top + cache.prefix_y[vis_start];
                        let y_max = (content_top + cache.prefix_y[vis_end])
                            .max(content_top + viewport.max.y);
                        let sub_rect =
                            Rect::from_x_y_ranges(ui.max_rect().x_range(), y_min..=y_max);

                        ui.scope_builder(egui::UiBuilder::new().max_rect(sub_rect), |viewport_ui| {
                            viewport_ui.spacing_mut().item_spacing.y = 0.0_f32;
                            for pos in vis_start..vis_end {
                                let v_idx = cache.filtered[pos];
                                let v = &rep.violations[v_idx];
                                let is_active_match = active_pos == Some(pos);
                                let before_y = viewport_ui.cursor().top();
                                let rail_color = match v.severity {
                                    ViolationSeverity::Error => theme::ACCENT,
                                    ViolationSeverity::Warning => p.amber,
                                    ViolationSeverity::Unconnected => theme::BLUE,
                                    ViolationSeverity::Info => p.muted,
                                };
                                let sev_fill =
                                    rail_color.gamma_multiply(if dark { 0.16 } else { 0.11 });
                                let card_stroke = if is_active_match {
                                    Stroke::new(1.5_f32, p.amber)
                                } else {
                                    Stroke::new(1.0_f32, p.border)
                                };
                                let card = viewport_ui
                                    .push_id(v_idx, |ui| {
                                        egui::Frame::new()
                                            .fill(p.panel)
                                            .stroke(card_stroke)
                                            .corner_radius(6)
                                            .inner_margin(egui::Margin::symmetric(12, 8))
                                            .show(ui, |ui| {
                                                ui.spacing_mut().item_spacing.y = base_spacing_y;
                                                ui.set_width(ui.available_width().max(1.0_f32));
                                                egui::Sides::new()
                                                    .height(24.0_f32)
                                                    .spacing(8.0_f32)
                                                    .shrink_left()
                                                    .show(
                                                        ui,
                                                        |ui| {
                                                            ui.allocate_ui_with_layout(
                                                                egui::vec2(
                                                                    ui.available_width()
                                                                        .max(1.0_f32),
                                                                    24.0_f32,
                                                                ),
                                                                egui::Layout::left_to_right(
                                                                    Align::Center,
                                                                )
                                                                .with_main_wrap(true),
                                                                |ui| {
                                                                    chip_pill(
                                                                        ui,
                                                                        v.severity.label(),
                                                                        sev_fill,
                                                                        rail_color.gamma_multiply(
                                                                            0.45_f32,
                                                                        ),
                                                                        p.ink_on(
                                                                            rail_color, sev_fill,
                                                                        ),
                                                                    );
                                                                    chip_pill(
                                                                        ui,
                                                                        &format!("[{}]", v.code),
                                                                        p.plinth,
                                                                        p.hairline,
                                                                        p.text,
                                                                    );
                                                                    if let Some(sheet) = &v.sheet {
                                                                        chip_pill(
                                                                            ui,
                                                                            &format!(
                                                                                "Sheet {sheet}"
                                                                            ),
                                                                            p.plinth,
                                                                            p.hairline,
                                                                            p.muted,
                                                                        );
                                                                    }
                                                                },
                                                            );
                                                        },
                                                        |ui| {
                                                            ui.spacing_mut().item_spacing.x =
                                                                6.0_f32;
                                                            if ui
                                                                .add(
                                                                    egui::Button::new(
                                                                        RichText::new("Copy")
                                                                            .size(11.5_f32),
                                                                    )
                                                                    .small(),
                                                                )
                                                                .clicked()
                                                            {
                                                                let mut full = format!(
                                                                    "[{}]: {}",
                                                                    v.code, v.title
                                                                );
                                                                if let Some(rule) = &v.rule {
                                                                    full.push_str(&format!(
                                                                        "\n  Rule: {rule}"
                                                                    ));
                                                                }
                                                                for loc in &v.locations {
                                                                    full.push_str(&format!(
                                                                        "\n  {loc}"
                                                                    ));
                                                                }
                                                                copy_req = Some((
                                                                    full,
                                                                    format!(
                                                                        "Copied [{}] violation",
                                                                        v.code
                                                                    ),
                                                                ));
                                                            }
                                                            ui.label(
                                                                RichText::new(format!(
                                                                    "L{}",
                                                                    v.line
                                                                ))
                                                                .monospace()
                                                                .size(11.0_f32)
                                                                .color(p.muted),
                                                            );
                                                        },
                                                    );
                                                ui.add_space(3.0_f32);
                                                ui.add(
                                                    egui::Label::new(
                                                        design::semibold(
                                                            &v.title,
                                                            theme::SMALL_TEXT,
                                                        )
                                                        .color(p.text),
                                                    )
                                                    .wrap(),
                                                );
                                                if let Some(rule) = &v.rule {
                                                    ui.label(
                                                        RichText::new(format!("Rule: {rule}"))
                                                            .size(11.5_f32)
                                                            .color(p.muted),
                                                    );
                                                }
                                                for loc in &v.locations {
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(loc)
                                                                .monospace()
                                                                .size(11.5_f32)
                                                                .color(
                                                                    p.text.gamma_multiply(0.88_f32),
                                                                ),
                                                        )
                                                        .selectable(true)
                                                        .wrap(),
                                                    );
                                                }
                                            })
                                    })
                                    .inner;
                                // Left severity rail accent
                                let r = card.response.rect;
                                let rail = Rect::from_min_max(
                                    Pos2::new(r.left() + 1.0_f32, r.top() + 4.0_f32),
                                    Pos2::new(r.left() + 3.5_f32, r.bottom() - 4.0_f32),
                                );
                                if rail.height() > 1.0_f32 {
                                    viewport_ui.painter().rect_filled(rail, 1, rail_color);
                                }
                                viewport_ui.add_space(card_gap);
                                let actual_h =
                                    (viewport_ui.cursor().top() - before_y).max(20.0_f32);
                                if (actual_h - cache.heights[v_idx]).abs() > 0.5_f32 {
                                    cache.heights[v_idx] = actual_h;
                                    cache.prefix_dirty = true;
                                }
                            }
                        });
                    });
                self.pending_scroll_to_match = pending_scroll;
                if let Some((txt, toast)) = copy_req {
                    copy_with_toast(ui.ctx(), actions, txt, toast);
                }
            }
            OutlineBody::Sections { sections, cache } => {
                if self.truncated && !shell::shell_truncation_banner_active(ui.ctx()) {
                    chrome_kit::amber_notice_banner(
                        ui,
                        "Outline preview truncated at 24 MiB — entries past the limit are omitted.",
                    );
                }
                let mut cmd_open: Option<bool> = None;
                let needle = self.needle_lower.as_str();
                let filtering = !needle.is_empty();
                let has_secrets = cache.has_secrets;
                let filtered_count = cache.filtered_match_count;
                let hosted = self.hosted_chrome;
                let show_bar =
                    sections.len() > 1 || has_secrets || (!hosted && filtering);

                // ONE frameless 28px hairline bar: +All / −All (+ Mask secrets when secrets exist),
                // suppressed completely when there is <= 1 section and no secrets.
                if show_bar {
                    hairline_bar_28(
                        ui,
                        |ui| {
                            if sections.len() > 1 {
                                if compact_action_button(ui, "+All", p)
                                    .on_hover_text("Expand all sections")
                                    .clicked()
                                {
                                    cmd_open = Some(true);
                                }
                                if compact_action_button(ui, "−All", p)
                                    .on_hover_text("Collapse all sections")
                                    .clicked()
                                {
                                    cmd_open = Some(false);
                                }
                            }
                            if has_secrets {
                                if sections.len() > 1 {
                                    design::divider_v(ui, 14.0_f32);
                                }
                                if compact_seg_button(ui, "Mask secrets", self.mask_secrets, p)
                                    .on_hover_text(
                                        "Mask values of keys matching secret/token/password patterns",
                                    )
                                    .clicked()
                                {
                                    self.mask_secrets = !self.mask_secrets;
                                }
                            }
                        },
                        |ui| {
                            if filtering && !hosted {
                                let stat_fg = if filtered_count > 0 {
                                    p.ink(p.accent)
                                } else {
                                    p.muted
                                };
                                chip_pill(
                                    ui,
                                    &counted(filtered_count, "match", "matches"),
                                    p.plinth,
                                    p.hairline,
                                    stat_fg,
                                );
                            }
                        },
                    );
                }

                if let Some(open) = cmd_open {
                    if filtering {
                        cache.filter_force_open = open;
                    } else {
                        cache.section_open.fill(open);
                    }
                    cache.sync_epoch = cache.sync_epoch.wrapping_add(1);
                    cache.heights.clear();
                    cache.prefix_dirty = true;
                }

                let active_target: Option<(usize, Option<usize>)> =
                    if filtering && cache.filtered_match_count > 0 {
                        let mut rem = self.active_match.min(cache.filtered_match_count - 1);
                        let mut found = None;
                        for (pos, fs) in cache.filtered.iter().enumerate() {
                            let slots = fs.visible_count.max(1);
                            if rem < slots {
                                found = Some((pos, (fs.visible_count > 0).then_some(rem)));
                                break;
                            }
                            rem -= slots;
                        }
                        found
                    } else {
                        None
                    };
                if self.pending_scroll_to_match
                    && active_target.is_some()
                    && !cache.filter_force_open
                {
                    cache.filter_force_open = true;
                    cache.heights.clear();
                    cache.prefix_dirty = true;
                }

                let mask_secrets = self.mask_secrets;
                let mut pending_scroll = self.pending_scroll_to_match;
                let mut copy_req: Option<(String, String)> = None;
                let zebra_fill = if dark {
                    p.panel.lerp_to_gamma(p.field, 0.45_f32)
                } else {
                    p.panel.lerp_to_gamma(p.header, 0.32_f32)
                };

                egui::ScrollArea::vertical()
                    .id_salt("config-outline-scroll")
                    .auto_shrink([false, false])
                    .show_viewport(ui, |ui, viewport| {
                        if cache.filtered.is_empty() {
                            pending_scroll = false;
                            ui.label(
                                RichText::new("No config sections or keys match the current filter.")
                                    .size(theme::SMALL_TEXT)
                                    .color(p.muted),
                            );
                            return;
                        }

                        let avail_w = ui.available_width().max(120.0_f32);
                        let base_spacing_y = ui.spacing().item_spacing.y;
                        let card_gap = 5.0_f32 + base_spacing_y;
                        cache.ensure_layout(avail_w, filtering);

                        let total = cache.filtered.len();
                        let total_h = cache.prefix_y[total];
                        ui.set_height(total_h);

                        if pending_scroll {
                            pending_scroll = false;
                            if let Some((t_pos, t_row)) = active_target {
                                if t_pos < total {
                                    let content_top = ui.max_rect().top();
                                    let extra_y = t_row.map_or(0.0_f32, |r| {
                                        cache.open_overhead_h + (r as f32) * cache.entry_stride
                                    });
                                    let target_rect = Rect::from_min_size(
                                        Pos2::new(
                                            ui.max_rect().left(),
                                            content_top + cache.prefix_y[t_pos] + extra_y,
                                        ),
                                        egui::vec2(avail_w, cache.entry_stride),
                                    );
                                    ui.scroll_to_rect(target_rect, Some(Align::Center));
                                }
                            }
                        }

                        let overscan = 160.0_f32;
                        let vis_top = (viewport.min.y - overscan).max(0.0_f32);
                        let vis_bot = (viewport.max.y + overscan).min(total_h);
                        let vis_start = cache.prefix_y[1..=total]
                            .partition_point(|&bot| bot <= vis_top)
                            .min(total);
                        let vis_end = cache.prefix_y[..total]
                            .partition_point(|&top| top < vis_bot)
                            .max(vis_start)
                            .min(total);

                        if vis_start >= vis_end {
                            return;
                        }

                        let content_top = ui.max_rect().top();
                        let vis_screen_top = content_top + viewport.min.y - overscan;
                        let vis_screen_bot = content_top + viewport.max.y + overscan;
                        let y_min = content_top + cache.prefix_y[vis_start];
                        let y_max = (content_top + cache.prefix_y[vis_end])
                            .max(content_top + viewport.max.y);
                        let sub_rect =
                            Rect::from_x_y_ranges(ui.max_rect().x_range(), y_min..=y_max);

                        let entry_stride = cache.entry_stride;
                        let stride_calibrated = cache.stride_calibrated;
                        let mut calibrated_stride: Option<f32> = None;
                        let mut need_reestimate_all = false;

                        ui.scope_builder(egui::UiBuilder::new().max_rect(sub_rect), |viewport_ui| {
                            viewport_ui.spacing_mut().item_spacing.y = 0.0_f32;
                            for pos in vis_start..vis_end {
                                let sec_idx = cache.filtered[pos].sec_idx;
                                let visible_count = cache.filtered[pos].visible_count;
                                let sec = &sections[sec_idx];
                                let explicit_open = if filtering {
                                    Some(cache.filter_force_open)
                                } else if cache.section_synced_epoch[sec_idx] != cache.sync_epoch {
                                    cache.section_synced_epoch[sec_idx] = cache.sync_epoch;
                                    Some(cache.section_open[sec_idx])
                                } else {
                                    None
                                };
                                let entry_indices = cache.filtered[pos].entry_indices.as_deref();
                                let before_y = viewport_ui.cursor().top();
                                let mut hdr_clicked = false;
                                let mut hdr_openness = 0.0_f32;

                                let is_active_sec = active_target.is_some_and(|(tp, _)| tp == pos);
                                let sec_stroke = if is_active_sec {
                                    Stroke::new(1.5_f32, p.amber)
                                } else {
                                    Stroke::new(1.0_f32, p.border)
                                };
                                let card = viewport_ui
                                    .push_id(sec_idx, |ui| {
                                        egui::Frame::new()
                                            .fill(p.panel)
                                            .stroke(sec_stroke)
                                            .corner_radius(6)
                                            .inner_margin(egui::Margin::symmetric(10, 7))
                                            .show(ui, |ui| {
                                                ui.spacing_mut().item_spacing.y = base_spacing_y;
                                                ui.set_width(ui.available_width().max(1.0_f32));
                                                let header_text = format!(
                                                    "{}  ·  {}  ·  L{}",
                                                    sec.title,
                                                    counted(visible_count, "key", "keys"),
                                                    sec.line
                                                );
                                                let mut hdr = egui::CollapsingHeader::new(
                                                    design::semibold(
                                                        header_text,
                                                        theme::SMALL_TEXT,
                                                    )
                                                    .color(p.text),
                                                )
                                                .id_salt(("cfg-sec", sec_idx, &sec.title))
                                                .default_open(sec_idx < 8);
                                                if let Some(open) = explicit_open {
                                                    hdr = hdr.open(Some(open));
                                                }
                                                let resp = hdr.show(ui, |ui| {
                                                    if visible_count == 0 {
                                                        ui.label(
                                                            design::italic(
                                                                "(empty section)",
                                                                11.5_f32,
                                                            )
                                                            .color(p.muted),
                                                        );
                                                        return;
                                                    }
                                                    ui.spacing_mut().item_spacing.y = 1.0_f32;
                                                    let body_w = ui.available_width().max(1.0_f32);
                                                    let key_avail_w = body_w.max(160.0_f32);
                                                    let key_w = (key_avail_w * 0.28_f32)
                                                        .clamp(96.0_f32, 220.0_f32)
                                                        .min(
                                                            (key_avail_w - 200.0_f32).max(64.0_f32),
                                                        );
                                                    let badge_col_w = 44.0_f32;
                                                    let row_h = 22.0_f32;

                                                    let total_rows_h = ((visible_count as f32)
                                                        * entry_stride
                                                        - 1.0_f32)
                                                        .max(0.0_f32);
                                                    let (_rows_id, rows_rect) = ui.allocate_space(
                                                        egui::vec2(body_w, total_rows_h),
                                                    );
                                                    let rel_top =
                                                        (vis_screen_top - rows_rect.top())
                                                            .max(0.0_f32);
                                                    let rel_bot =
                                                        (vis_screen_bot - rows_rect.top())
                                                            .max(0.0_f32);
                                                    let row_start =
                                                        ((rel_top / entry_stride).floor() as usize)
                                                            .min(visible_count);
                                                    let row_end =
                                                        ((rel_bot / entry_stride).ceil() as usize)
                                                            .min(visible_count);

                                                    if row_start < row_end {
                                                        let r_min_y = rows_rect.top()
                                                            + (row_start as f32) * entry_stride;
                                                        let r_max_y = rows_rect.top()
                                                            + (row_end as f32) * entry_stride;
                                                        let row_sub_rect = Rect::from_x_y_ranges(
                                                            rows_rect.x_range(),
                                                            r_min_y..=r_max_y,
                                                        );
                                                        ui.scope_builder(
                                                            egui::UiBuilder::new()
                                                                .max_rect(row_sub_rect),
                                                            |row_ui| {
                                                                row_ui
                                                                    .spacing_mut()
                                                                    .item_spacing
                                                                    .y = 1.0_f32;
                                                                for row_i in row_start..row_end {
                                                                    let entry_idx =
                                                                        match entry_indices {
                                                                            Some(indices) => {
                                                                                indices[row_i]
                                                                            }
                                                                            None => row_i,
                                                                        };
                                                                    let entry =
                                                                        &sec.entries[entry_idx];
                                                                    let is_active_row = active_target
                                                                        == Some((pos, Some(row_i)));
                                                                    let row_fill = if is_active_row {
                                                                        p.selection
                                                                    } else if row_i % 2 == 1 {
                                                                        zebra_fill
                                                                    } else {
                                                                        Color32::TRANSPARENT
                                                                    };
                                                                    let r_before =
                                                                        row_ui.cursor().top();
                                                                    let row_resp = row_ui.push_id(
                                                                        entry_idx,
                                                                        |ui| {
                                                                            egui::Frame::new()
                                                                                .fill(row_fill)
                                                                                .corner_radius(3)
                                                                                .inner_margin(
                                                                                    egui::Margin::symmetric(
                                                                                        6, 1,
                                                                                    ),
                                                                                )
                                                                                .show(ui, |ui| {
                                                                                    ui.set_width(
                                                                                        ui.available_width()
                                                                                            .max(1.0_f32),
                                                                                    );
                                                                                    egui::Sides::new()
                                                                                        .height(row_h)
                                                                                        .spacing(8.0_f32)
                                                                                        .shrink_left()
                                                                                        .show(
                                                                                            ui,
                                                                                            |ui| {
                                                                                                ui.spacing_mut()
                                                                                                    .item_spacing
                                                                                                    .x = 8.0_f32;
                                                                                                let kjob = highlighted_job(
                                                                                                    &entry.key,
                                                                                                    needle,
                                                                                                    FontId::monospace(12.0_f32),
                                                                                                    p.text,
                                                                                                    p.selection,
                                                                                                    key_w,
                                                                                                );
                                                                                                ui.allocate_ui_with_layout(
                                                                                                    egui::vec2(key_w, row_h),
                                                                                                    egui::Layout::left_to_right(
                                                                                                        Align::Center,
                                                                                                    ),
                                                                                                    |ui| {
                                                                                                        ui.set_min_width(key_w);
                                                                                                        let kresp = ui.add(
                                                                                                            egui::Label::new(kjob)
                                                                                                                .truncate(),
                                                                                                        );
                                                                                                        if entry.key.len() > 22 {
                                                                                                            let _ = lazy_hover_text(
                                                                                                                kresp,
                                                                                                                || entry.key.clone(),
                                                                                                            );
                                                                                                        }
                                                                                                    },
                                                                                                );
                                                                                                let (badge_col, val_col) =
                                                                                                    match entry.kind {
                                                                                                        ConfigValKind::String => (
                                                                                                            theme::GREEN,
                                                                                                            p.ink(theme::GREEN),
                                                                                                        ),
                                                                                                        ConfigValKind::Number => (
                                                                                                            p.amber,
                                                                                                            p.ink(p.amber),
                                                                                                        ),
                                                                                                        ConfigValKind::Bool => (
                                                                                                            theme::BLUE,
                                                                                                            p.ink(theme::BLUE),
                                                                                                        ),
                                                                                                        ConfigValKind::List
                                                                                                        | ConfigValKind::InlineMap => (
                                                                                                            p.accent,
                                                                                                            p.ink(p.accent),
                                                                                                        ),
                                                                                                        ConfigValKind::Null => (
                                                                                                            p.muted,
                                                                                                            p.muted,
                                                                                                        ),
                                                                                                    };
                                                                                                let bfill = badge_col
                                                                                                    .gamma_multiply(0.12_f32);
                                                                                                ui.allocate_ui_with_layout(
                                                                                                    egui::vec2(badge_col_w, row_h),
                                                                                                    egui::Layout::left_to_right(
                                                                                                        Align::Center,
                                                                                                    ),
                                                                                                    |ui| {
                                                                                                        ui.set_min_width(
                                                                                                            badge_col_w,
                                                                                                        );
                                                                                                        chip_pill(
                                                                                                            ui,
                                                                                                            entry.kind.tag(),
                                                                                                            bfill,
                                                                                                            badge_col
                                                                                                                .gamma_multiply(
                                                                                                                    0.35_f32,
                                                                                                                ),
                                                                                                            p.ink_on(
                                                                                                                badge_col, bfill,
                                                                                                            ),
                                                                                                        );
                                                                                                    },
                                                                                                );
                                                                                                let is_masked =
                                                                                                    mask_secrets && entry.is_secret;
                                                                                                let display_val = if is_masked {
                                                                                                    "••••••••".to_owned()
                                                                                                } else {
                                                                                                    single_line_excerpt(
                                                                                                        &entry.value,
                                                                                                        240,
                                                                                                    )
                                                                                                };
                                                                                                let val_w = ui
                                                                                                    .available_width()
                                                                                                    .max(24.0_f32);
                                                                                                let vjob = highlighted_job(
                                                                                                    &display_val,
                                                                                                    if is_masked { "" } else { needle },
                                                                                                    FontId::monospace(12.0_f32),
                                                                                                    val_col,
                                                                                                    p.selection,
                                                                                                    val_w,
                                                                                                );
                                                                                                let vresp = ui.add(
                                                                                                    egui::Label::new(vjob)
                                                                                                        .selectable(true)
                                                                                                        .truncate(),
                                                                                                );
                                                                                                if !is_masked
                                                                                                    && entry.value.len() > 48
                                                                                                {
                                                                                                    let _ = lazy_hover_text(
                                                                                                        vresp,
                                                                                                        || {
                                                                                                            single_line_excerpt(
                                                                                                                &entry.value,
                                                                                                                400,
                                                                                                            )
                                                                                                        },
                                                                                                    );
                                                                                                }
                                                                                            },
                                                                                            |ui| {
                                                                                                ui.spacing_mut()
                                                                                                    .item_spacing
                                                                                                    .x = 6.0_f32;
                                                                                                if ui
                                                                                                    .add(
                                                                                                        egui::Button::new(
                                                                                                            RichText::new("Copy")
                                                                                                                .size(11.5_f32),
                                                                                                        )
                                                                                                        .small(),
                                                                                                    )
                                                                                                    .clicked()
                                                                                                {
                                                                                                    copy_req = Some((
                                                                                                        entry.value.clone(),
                                                                                                        format!(
                                                                                                            "Copied {}",
                                                                                                            entry.key
                                                                                                        ),
                                                                                                    ));
                                                                                                }
                                                                                                ui.label(
                                                                                                    RichText::new(format!(
                                                                                                        "L{}",
                                                                                                        entry.line
                                                                                                    ))
                                                                                                    .monospace()
                                                                                                    .size(10.5_f32)
                                                                                                    .color(p.muted),
                                                                                                );
                                                                                            },
                                                                                        );
                                                                                })
                                                                        },
                                                                    );
                                                                    if is_active_row {
                                                                        let rr = row_resp.inner.response.rect;
                                                                        row_ui.painter().rect_filled(
                                                                            Rect::from_min_size(
                                                                                rr.left_top(),
                                                                                egui::vec2(
                                                                                    2.5_f32,
                                                                                    rr.height(),
                                                                                ),
                                                                            ),
                                                                            1,
                                                                            p.amber,
                                                                        );
                                                                    }
                                                                    if !stride_calibrated
                                                                        && calibrated_stride
                                                                            .is_none()
                                                                    {
                                                                        let measured =
                                                                            (row_ui.cursor().top()
                                                                                - r_before)
                                                                                .max(18.0_f32);
                                                                        calibrated_stride =
                                                                            Some(measured);
                                                                    }
                                                                }
                                                            },
                                                        );
                                                    }
                                                });
                                                hdr_clicked = resp.header_response.clicked();
                                                hdr_openness = resp.openness;
                                            })
                                    })
                                    .inner;
                                design::specimen_card_chrome(
                                    viewport_ui.painter(),
                                    card.response.rect,
                                    6.0_f32,
                                    None,
                                    p,
                                    dark,
                                );
                                viewport_ui.add_space(card_gap);
                                let actual_h =
                                    (viewport_ui.cursor().top() - before_y).max(20.0_f32);
                                if !filtering && hdr_clicked {
                                    cache.section_open[sec_idx] = !cache.section_open[sec_idx];
                                    cache.heights[pos] = cache.estimate_section_height(
                                        cache.section_open[sec_idx],
                                        visible_count,
                                    );
                                    cache.prefix_dirty = true;
                                } else if hdr_openness == 0.0_f32 {
                                    if !cache.closed_calibrated {
                                        cache.closed_calibrated = true;
                                        if (actual_h - cache.closed_card_h).abs() > 0.5_f32 {
                                            cache.closed_card_h = actual_h;
                                            need_reestimate_all = true;
                                        }
                                    }
                                    if (actual_h - cache.heights[pos]).abs() > 0.5_f32 {
                                        cache.heights[pos] = actual_h;
                                        cache.prefix_dirty = true;
                                    }
                                } else if hdr_openness == 1.0_f32 {
                                    if visible_count == 0 {
                                        if !cache.empty_calibrated {
                                            cache.empty_calibrated = true;
                                            if (actual_h - cache.empty_card_h).abs() > 0.5_f32 {
                                                cache.empty_card_h = actual_h;
                                                need_reestimate_all = true;
                                            }
                                        }
                                    } else if !cache.open_calibrated {
                                        cache.open_calibrated = true;
                                        let overhead = (actual_h
                                            - (visible_count as f32) * entry_stride)
                                            .max(24.0_f32);
                                        if (overhead - cache.open_overhead_h).abs() > 0.5_f32 {
                                            cache.open_overhead_h = overhead;
                                            need_reestimate_all = true;
                                        }
                                    }
                                    if (actual_h - cache.heights[pos]).abs() > 0.5_f32 {
                                        cache.heights[pos] = actual_h;
                                        cache.prefix_dirty = true;
                                    }
                                }
                            }
                        });

                        if let Some(stride) = calibrated_stride {
                            cache.stride_calibrated = true;
                            if (stride - cache.entry_stride).abs() > 0.25_f32 {
                                cache.entry_stride = stride;
                                need_reestimate_all = true;
                            }
                        }
                        if need_reestimate_all {
                            cache.heights.clear();
                            cache.prefix_dirty = true;
                        }
                    });

                self.pending_scroll_to_match = pending_scroll;
                if let Some((txt, toast)) = copy_req {
                    copy_with_toast(ui.ctx(), actions, txt, toast);
                }
            }
        }
    }
}
