//! Display-row layout, hunk folding, split pairing, word-level diffing, and syntax highlighting.

use super::parse::{DiffFile, DiffHunk, DiffLineKind, ParsedDiff};
use super::MAX_DISPLAY_LINE_BYTES;
use crate::desktop::renderers::probe;
use crate::desktop::theme;
use eframe::egui::{self, Align, Color32, FontId};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DiffSyntaxKind {
    Markdown,
    Json,
    YamlToml,
    Markup,
    Csv,
    Sql,
    HashScript,
    CStyle,
    Plain,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct FileFormatMeta {
    pub(super) syntax: DiffSyntaxKind,
    pub(super) is_markdown: bool,
    pub(super) is_prose: bool,
    pub(super) tag: &'static str,
    pub(super) color: Color32,
}

#[derive(Clone, Debug)]
pub(super) struct SplitHalf {
    pub(super) line_idx: usize,
    pub(super) slice: Range<usize>,
    pub(super) is_first: bool,
    pub(super) is_last_in_line: bool,
}

#[derive(Clone, Debug)]
pub(super) enum DisplayRow {
    Preamble(usize),
    FileHeader {
        file_idx: usize,
    },
    FileMeta {
        file_idx: usize,
        meta_idx: usize,
    },
    HunkHeader {
        file_idx: usize,
        hunk_idx: usize,
    },
    DiffLine {
        file_idx: usize,
        hunk_idx: usize,
        line_idx: usize,
        slice: Range<usize>,
        is_first: bool,
        is_last_in_line: bool,
        is_last_in_hunk: bool,
    },
    SplitPair {
        file_idx: usize,
        hunk_idx: usize,
        left: Option<SplitHalf>,
        right: Option<SplitHalf>,
        is_last_in_hunk: bool,
    },
    CollapsedContext {
        count: usize,
        is_last_in_hunk: bool,
    },
    Spacer,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct DiffMatch {
    pub(super) display_row: usize,
    pub(super) side: u8, // 0 = unified or split-left, 1 = split-right
    pub(super) start: usize,
    pub(super) end: usize,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_display_rows(
    parsed: &ParsedDiff,
    compact: bool,
    show_single_file_header: bool,
    collapsed_files: &HashSet<usize>,
    effective_split: bool,
    wrap_cols: Option<usize>,
    display_rows: &mut Vec<DisplayRow>,
    file_row_offsets: &mut Vec<usize>,
) {
    display_rows.clear();
    file_row_offsets.clear();
    file_row_offsets.resize(parsed.files.len(), 0);

    if !compact && !parsed.preamble.is_empty() {
        let has_non_empty = parsed.preamble.iter().any(|l| !l.trim().is_empty());
        if has_non_empty {
            for idx in 0..parsed.preamble.len() {
                display_rows.push(DisplayRow::Preamble(idx));
            }
            display_rows.push(DisplayRow::Spacer);
        }
    }

    let hide_single_header = !show_single_file_header && parsed.files.len() == 1;

    for (file_idx, file) in parsed.files.iter().enumerate() {
        file_row_offsets[file_idx] = display_rows.len();
        if !hide_single_header {
            display_rows.push(DisplayRow::FileHeader { file_idx });
            if collapsed_files.contains(&file_idx) {
                display_rows.push(DisplayRow::Spacer);
                continue;
            }
        }

        if !compact || file.hunks.is_empty() {
            for meta_idx in 0..file.meta_lines.len() {
                display_rows.push(DisplayRow::FileMeta { file_idx, meta_idx });
            }
        }

        for (hunk_idx, hunk) in file.hunks.iter().enumerate() {
            display_rows.push(DisplayRow::HunkHeader { file_idx, hunk_idx });
            let emitted = build_hunk_display_rows(
                file_idx,
                hunk_idx,
                hunk,
                compact,
                effective_split,
                wrap_cols,
            );
            display_rows.extend(emitted);
            display_rows.push(DisplayRow::Spacer);
        }
    }
}

pub(super) fn clip_display_line(line: &str) -> &str {
    if line.len() <= MAX_DISPLAY_LINE_BYTES {
        return line;
    }
    let mut idx = MAX_DISPLAY_LINE_BYTES;
    while idx > 0 && !line.is_char_boundary(idx) {
        idx -= 1;
    }
    &line[..idx]
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_highlighted_job(
    text: &str,
    font_id: FontId,
    color: Color32,
    italics: bool,
    row_matches: &[DiffMatch],
    first_match_global_idx: usize,
    active_match: usize,
    p: theme::Palette,
    dark: bool,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob {
        halign: Align::LEFT,
        ..Default::default()
    };
    job.wrap.max_width = f32::INFINITY;
    let plain_fmt = egui::TextFormat {
        font_id: font_id.clone(),
        color,
        italics,
        ..Default::default()
    };
    if row_matches.is_empty() || text.is_empty() {
        job.append(text, 0.0_f32, plain_fmt);
        return job;
    }
    let mut cur = 0_usize;
    let len = text.len();
    for (local_i, m) in row_matches.iter().enumerate() {
        let s = m.start.min(len);
        let e = m.end.min(len);
        if s >= e || e <= cur || !text.is_char_boundary(s) || !text.is_char_boundary(e) {
            continue;
        }
        if s > cur {
            job.append(&text[cur..s], 0.0_f32, plain_fmt.clone());
        }
        let is_active = first_match_global_idx + local_i == active_match;
        let bg = if is_active {
            p.amber
        } else {
            p.amber
                .gamma_multiply(if dark { 0.30_f32 } else { 0.34_f32 })
        };
        let fg = if is_active {
            p.ink_on(Color32::from_rgb(18, 18, 16), bg)
        } else {
            p.ink_on(p.text, bg)
        };
        job.append(
            &text[s..e],
            0.0_f32,
            egui::TextFormat {
                font_id: font_id.clone(),
                color: fg,
                italics,
                background: bg,
                expand_bg: 1.0_f32,
                ..Default::default()
            },
        );
        cur = e;
    }
    if cur < len {
        job.append(&text[cur..], 0.0_f32, plain_fmt);
    }
    job
}

pub(super) fn find_matches_ci(haystack: &str, needle: &str) -> Vec<(usize, usize)> {
    crate::desktop::renderers::search_kit::find_matches_ci(haystack, needle)
}

pub(super) fn format_usize(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, ch) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

// ---------------------------------------------------------------------------
// Format-aware syntax detection, word-level diffing & wrapping
// ---------------------------------------------------------------------------

pub(super) fn detect_file_format(file: &DiffFile) -> FileFormatMeta {
    let effective_path = file
        .display_path
        .rsplit_once(" → ")
        .map(|(_, new_p)| new_p)
        .unwrap_or(file.display_path.as_str())
        .trim();
    let pres = probe::probe_path(effective_path, None);
    let leaf = effective_path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(effective_path);
    let ext = leaf
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    let leaf_lower = leaf.to_ascii_lowercase();

    let is_markdown = matches!(
        ext.as_str(),
        "md" | "markdown" | "mdx" | "mdown" | "mkd" | "mkdn"
    ) || matches!(pres.tag, "MD" | "MDX" | "MARKDOWN");

    let is_prose = is_markdown
        || matches!(
            ext.as_str(),
            "txt" | "text" | "rst" | "adoc" | "asciidoc" | "org" | "tex" | "latex"
        )
        || matches!(pres.tag, "TXT" | "RST" | "TEX" | "ADOC");

    let syntax = if is_markdown {
        DiffSyntaxKind::Markdown
    } else if matches!(
        ext.as_str(),
        "json" | "jsonl" | "ndjson" | "geojson" | "jsonc" | "ipynb" | "kicad_pro"
    ) || matches!(pres.tag, "JSON" | "JSONL" | "GEOJSON")
    {
        DiffSyntaxKind::Json
    } else if matches!(
        ext.as_str(),
        "yaml" | "yml" | "toml" | "ini" | "cfg" | "conf" | "env" | "properties"
    ) || matches!(pres.tag, "YAML" | "TOML" | "INI")
        || leaf_lower == "cargo.lock"
    {
        DiffSyntaxKind::YamlToml
    } else if matches!(
        ext.as_str(),
        "html" | "htm" | "xhtml" | "xml" | "svg" | "xaml" | "plist" | "csproj" | "pom"
    ) || matches!(pres.tag, "HTML" | "XML" | "SVG")
    {
        DiffSyntaxKind::Markup
    } else if matches!(ext.as_str(), "csv" | "tsv") || matches!(pres.tag, "CSV" | "TSV") {
        DiffSyntaxKind::Csv
    } else if ext == "sql" || pres.tag == "SQL" {
        DiffSyntaxKind::Sql
    } else if matches!(
        ext.as_str(),
        "py" | "pyi"
            | "pyw"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "rb"
            | "pl"
            | "pm"
            | "r"
            | "jl"
            | "ex"
            | "exs"
            | "nim"
            | "mk"
            | "makefile"
            | "dockerfile"
            | "cmake"
            | "tf"
            | "hcl"
    ) || matches!(
        leaf_lower.as_str(),
        "makefile" | "gnumakefile" | "dockerfile" | "cmakelists.txt" | "justfile" | "rakefile" | "gemfile"
    ) || matches!(pres.tag, "PY" | "SH" | "RB" | "MAKE" | "DOCKER" | "R" | "JL")
    {
        DiffSyntaxKind::HashScript
    } else if matches!(
        ext.as_str(),
        "rs" | "c"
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
            | "swift"
            | "m"
            | "mm"
            | "php"
            | "lua"
            | "zig"
            | "dart"
            | "d"
            | "groovy"
            | "gradle"
            | "proto"
            | "graphql"
            | "gql"
            | "css"
            | "scss"
            | "sass"
            | "less"
            | "glsl"
            | "wgsl"
            | "hlsl"
            | "metal"
            | "cu"
            | "cuh"
            | "v"
            | "sv"
            | "vh"
            | "svh"
    ) || pres.discipline == "Code"
    {
        DiffSyntaxKind::CStyle
    } else {
        DiffSyntaxKind::Plain
    };

    FileFormatMeta {
        syntax,
        is_markdown,
        is_prose,
        tag: pres.tag,
        color: pres.color,
    }
}

fn split_wrapped_line(line: &str, max_cols: usize) -> Vec<Range<usize>> {
    let limit = max_cols.max(16);
    let mut out = Vec::new();
    let mut seg_start = 0_usize;
    let mut cols = 0_usize;
    let mut last_space_after: Option<usize> = None;
    let mut last_space_cols = 0_usize;

    for (byte_idx, ch) in line.char_indices() {
        let w = if ch == '\t' {
            4
        } else if ch.is_ascii() {
            1
        } else {
            2
        };
        if cols + w > limit && byte_idx > seg_start {
            let split_at = match last_space_after {
                Some(sp) if sp > seg_start && cols.saturating_sub(last_space_cols) <= 14 => sp,
                _ => byte_idx,
            };
            out.push(seg_start..split_at);
            seg_start = split_at;
            cols = line[seg_start..byte_idx]
                .chars()
                .map(|c| {
                    if c == '\t' {
                        4
                    } else if c.is_ascii() {
                        1
                    } else {
                        2
                    }
                })
                .sum();
            last_space_after = None;
            last_space_cols = 0;
        }
        cols += w;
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

fn line_wrap_segments(line: &str, wrap_cols: Option<usize>) -> Vec<Range<usize>> {
    let clipped = clip_display_line(line);
    match wrap_cols {
        Some(cols) if cols > 0 => split_wrapped_line(clipped, cols),
        _ => std::iter::once(0..clipped.len()).collect(),
    }
}

pub(super) fn build_hunk_display_rows(
    file_idx: usize,
    hunk_idx: usize,
    hunk: &DiffHunk,
    compact: bool,
    effective_split: bool,
    wrap_cols: Option<usize>,
) -> Vec<DisplayRow> {
    let n = hunk.lines.len();
    if n == 0 {
        return Vec::new();
    }

    let keep: Vec<bool> = if compact {
        let mut k = vec![false; n];
        for (i, line) in hunk.lines.iter().enumerate() {
            if !matches!(line.kind, DiffLineKind::Context) {
                k[i] = true;
                if i > 0 {
                    k[i - 1] = true;
                }
                if i + 1 < n {
                    k[i + 1] = true;
                }
            }
        }
        k
    } else {
        vec![true; n]
    };

    let mut emitted: Vec<DisplayRow> = Vec::new();
    let mut i = 0_usize;

    if !effective_split {
        while i < n {
            if keep[i] {
                let segs = line_wrap_segments(&hunk.lines[i].text, wrap_cols);
                let seg_count = segs.len();
                for (si, seg) in segs.into_iter().enumerate() {
                    emitted.push(DisplayRow::DiffLine {
                        file_idx,
                        hunk_idx,
                        line_idx: i,
                        slice: seg,
                        is_first: si == 0,
                        is_last_in_line: si + 1 == seg_count,
                        is_last_in_hunk: false,
                    });
                }
                i += 1;
            } else {
                let start = i;
                while i < n && !keep[i] {
                    i += 1;
                }
                emitted.push(DisplayRow::CollapsedContext {
                    count: i - start,
                    is_last_in_hunk: false,
                });
            }
        }
    } else {
        while i < n {
            if !keep[i] {
                let start = i;
                while i < n && !keep[i] {
                    i += 1;
                }
                emitted.push(DisplayRow::CollapsedContext {
                    count: i - start,
                    is_last_in_hunk: false,
                });
                continue;
            }
            match hunk.lines[i].kind {
                DiffLineKind::Context => {
                    let segs = line_wrap_segments(&hunk.lines[i].text, wrap_cols);
                    let sc = segs.len();
                    for (si, seg) in segs.into_iter().enumerate() {
                        let half = SplitHalf {
                            line_idx: i,
                            slice: seg,
                            is_first: si == 0,
                            is_last_in_line: si + 1 == sc,
                        };
                        emitted.push(DisplayRow::SplitPair {
                            file_idx,
                            hunk_idx,
                            left: Some(half.clone()),
                            right: Some(half),
                            is_last_in_hunk: false,
                        });
                    }
                    i += 1;
                }
                DiffLineKind::Removed => {
                    let rem_start = i;
                    while i < n && keep[i] && hunk.lines[i].kind == DiffLineKind::Removed {
                        i += 1;
                    }
                    let rem_end = i;
                    let add_start = i;
                    while i < n && keep[i] && hunk.lines[i].kind == DiffLineKind::Added {
                        i += 1;
                    }
                    let add_end = i;
                    let pairs = (rem_end - rem_start).max(add_end - add_start);
                    for k in 0..pairs {
                        let left_idx = (rem_start + k < rem_end).then_some(rem_start + k);
                        let right_idx = (add_start + k < add_end).then_some(add_start + k);
                        let left_segs = left_idx
                            .map(|idx| line_wrap_segments(&hunk.lines[idx].text, wrap_cols))
                            .unwrap_or_default();
                        let right_segs = right_idx
                            .map(|idx| line_wrap_segments(&hunk.lines[idx].text, wrap_cols))
                            .unwrap_or_default();
                        let rows_n = left_segs.len().max(right_segs.len()).max(1);
                        for si in 0..rows_n {
                            let left = left_idx.and_then(|idx| {
                                left_segs.get(si).map(|seg| SplitHalf {
                                    line_idx: idx,
                                    slice: seg.clone(),
                                    is_first: si == 0,
                                    is_last_in_line: si + 1 == left_segs.len(),
                                })
                            });
                            let right = right_idx.and_then(|idx| {
                                right_segs.get(si).map(|seg| SplitHalf {
                                    line_idx: idx,
                                    slice: seg.clone(),
                                    is_first: si == 0,
                                    is_last_in_line: si + 1 == right_segs.len(),
                                })
                            });
                            emitted.push(DisplayRow::SplitPair {
                                file_idx,
                                hunk_idx,
                                left,
                                right,
                                is_last_in_hunk: false,
                            });
                        }
                    }
                }
                DiffLineKind::Added => {
                    let segs = line_wrap_segments(&hunk.lines[i].text, wrap_cols);
                    let sc = segs.len();
                    for (si, seg) in segs.into_iter().enumerate() {
                        emitted.push(DisplayRow::SplitPair {
                            file_idx,
                            hunk_idx,
                            left: None,
                            right: Some(SplitHalf {
                                line_idx: i,
                                slice: seg,
                                is_first: si == 0,
                                is_last_in_line: si + 1 == sc,
                            }),
                            is_last_in_hunk: false,
                        });
                    }
                    i += 1;
                }
                DiffLineKind::Meta => {
                    let segs = line_wrap_segments(&hunk.lines[i].text, wrap_cols);
                    let sc = segs.len();
                    for (si, seg) in segs.into_iter().enumerate() {
                        emitted.push(DisplayRow::SplitPair {
                            file_idx,
                            hunk_idx,
                            left: Some(SplitHalf {
                                line_idx: i,
                                slice: seg,
                                is_first: si == 0,
                                is_last_in_line: si + 1 == sc,
                            }),
                            right: None,
                            is_last_in_hunk: false,
                        });
                    }
                    i += 1;
                }
            }
        }
    }

    if let Some(
        DisplayRow::DiffLine {
            is_last_in_hunk, ..
        }
        | DisplayRow::SplitPair {
            is_last_in_hunk, ..
        }
        | DisplayRow::CollapsedContext {
            is_last_in_hunk, ..
        },
    ) = emitted.last_mut()
    {
        *is_last_in_hunk = true;
    }
    emitted
}

const MAX_EAGER_WORD_DIFF_PAIRS: usize = 2_000;

pub(super) fn compute_all_inline_changes(parsed: &ParsedDiff) -> HashMap<(usize, usize, usize), Vec<Range<usize>>> {
    let mut map = HashMap::new();
    let mut evaluated_pairs = 0_usize;
    'files: for (file_idx, file) in parsed.files.iter().enumerate() {
        for (hunk_idx, hunk) in file.hunks.iter().enumerate() {
            let n = hunk.lines.len();
            let mut i = 0_usize;
            while i < n {
                if hunk.lines[i].kind == DiffLineKind::Removed {
                    let rem_start = i;
                    while i < n && hunk.lines[i].kind == DiffLineKind::Removed {
                        i += 1;
                    }
                    let rem_end = i;
                    let add_start = i;
                    while i < n && hunk.lines[i].kind == DiffLineKind::Added {
                        i += 1;
                    }
                    let add_end = i;
                    let pairs = (rem_end - rem_start).min(add_end - add_start);
                    for k in 0..pairs {
                        if evaluated_pairs >= MAX_EAGER_WORD_DIFF_PAIRS {
                            break 'files;
                        }
                        evaluated_pairs += 1;
                        let r_idx = rem_start + k;
                        let a_idx = add_start + k;
                        let old_s = clip_display_line(&hunk.lines[r_idx].text);
                        let new_s = clip_display_line(&hunk.lines[a_idx].text);
                        let (r_ranges, a_ranges) = compute_word_diff_ranges(old_s, new_s);
                        if !r_ranges.is_empty() {
                            map.insert((file_idx, hunk_idx, r_idx), r_ranges);
                        }
                        if !a_ranges.is_empty() {
                            map.insert((file_idx, hunk_idx, a_idx), a_ranges);
                        }
                    }
                } else {
                    i += 1;
                }
            }
        }
    }
    map
}

fn tokenize_diff_words(s: &str) -> Vec<Range<usize>> {
    let mut toks = Vec::new();
    let bytes = s.as_bytes();
    let len = bytes.len();
    let mut i = 0_usize;
    while i < len {
        let start = i;
        let Some(ch) = s[i..].chars().next() else {
            break;
        };
        if ch.is_ascii_alphanumeric() || ch == '_' {
            i += ch.len_utf8();
            while let Some(c) = s[i..].chars().next() {
                if c.is_ascii_alphanumeric() || c == '_' {
                    i += c.len_utf8();
                } else {
                    break;
                }
            }
        } else if ch == ' ' || ch == '\t' {
            i += 1;
            while i < len && matches!(bytes[i], b' ' | b'\t') {
                i += 1;
            }
        } else if !ch.is_ascii() && ch.is_alphanumeric() {
            i += ch.len_utf8();
            while let Some(c) = s[i..].chars().next() {
                if !c.is_ascii() && c.is_alphanumeric() {
                    i += c.len_utf8();
                } else {
                    break;
                }
            }
        } else {
            i += ch.len_utf8();
        }
        toks.push(start..i);
    }
    toks
}

fn compute_word_diff_ranges(old: &str, new: &str) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    if old.is_empty() || new.is_empty() || old == new || old.len() > 2048 || new.len() > 2048 {
        return (Vec::new(), Vec::new());
    }
    let old_toks = tokenize_diff_words(old);
    let new_toks = tokenize_diff_words(new);
    if old_toks.is_empty() || new_toks.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let mut prefix = 0_usize;
    while prefix < old_toks.len()
        && prefix < new_toks.len()
        && old[old_toks[prefix].clone()] == new[new_toks[prefix].clone()]
    {
        prefix += 1;
    }

    let mut suffix = 0_usize;
    while prefix + suffix < old_toks.len()
        && prefix + suffix < new_toks.len()
        && old[old_toks[old_toks.len() - 1 - suffix].clone()]
            == new[new_toks[new_toks.len() - 1 - suffix].clone()]
    {
        suffix += 1;
    }

    let old_mid = &old_toks[prefix..old_toks.len() - suffix];
    let new_mid = &new_toks[prefix..new_toks.len() - suffix];
    let mut old_matched = vec![true; old_toks.len()];
    let mut new_matched = vec![true; new_toks.len()];
    for m in &mut old_matched[prefix..old_toks.len() - suffix] {
        *m = false;
    }
    for m in &mut new_matched[prefix..new_toks.len() - suffix] {
        *m = false;
    }

    let m = old_mid.len();
    let n = new_mid.len();
    if m > 0 && n > 0 && m.saturating_mul(n) <= 16_384 {
        let cols = n + 1;
        let mut dp = vec![0u16; (m + 1) * cols];
        for i in (0..m).rev() {
            let os = &old[old_mid[i].clone()];
            for j in (0..n).rev() {
                dp[i * cols + j] = if os == &new[new_mid[j].clone()] {
                    dp[(i + 1) * cols + (j + 1)].saturating_add(1)
                } else {
                    dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
                };
            }
        }
        let mut i = 0_usize;
        let mut j = 0_usize;
        while i < m && j < n {
            if old[old_mid[i].clone()] == new[new_mid[j].clone()] {
                old_matched[prefix + i] = true;
                new_matched[prefix + j] = true;
                i += 1;
                j += 1;
            } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
                i += 1;
            } else {
                j += 1;
            }
        }
    }

    // Require at least one shared non-whitespace token so completely unrelated lines
    // don't paint noisy full-line double washes.
    let shared_non_ws = old_toks
        .iter()
        .zip(old_matched.iter())
        .filter(|(r, &matched)| matched && !old[(*r).clone()].trim().is_empty())
        .count();
    if shared_non_ws == 0 {
        return (Vec::new(), Vec::new());
    }

    let collect_unmatched = |text: &str, toks: &[Range<usize>], matched: &[bool]| -> Vec<Range<usize>> {
        let mut ranges: Vec<Range<usize>> = Vec::new();
        for (r, &is_m) in toks.iter().zip(matched.iter()) {
            if !is_m {
                if let Some(last) = ranges.last_mut() {
                    if last.end == r.start {
                        last.end = r.end;
                        continue;
                    }
                }
                ranges.push(r.clone());
            }
        }
        ranges.retain(|r| !text[r.clone()].is_empty());
        // Coalesce adjacent changed spans separated only by short whitespace or
        // punctuation (<= 2 chars) so multi-word edits read as one calm span
        // instead of choppy per-word fragments.
        let mut merged: Vec<Range<usize>> = Vec::with_capacity(ranges.len());
        for r in ranges {
            if let Some(last) = merged.last_mut() {
                if r.start >= last.end
                    && text.is_char_boundary(last.end)
                    && text.is_char_boundary(r.start)
                {
                    let gap = &text[last.end..r.start];
                    if gap.chars().count() <= 2
                        && gap
                            .chars()
                            .all(|c| c.is_whitespace() || c.is_ascii_punctuation())
                    {
                        last.end = r.end;
                        continue;
                    }
                }
            }
            merged.push(r);
        }
        merged
    };

    (
        collect_unmatched(old, &old_toks, &old_matched),
        collect_unmatched(new, &new_toks, &new_matched),
    )
}

#[derive(Clone, Copy, Debug)]
struct SyntaxSpan {
    start: usize,
    end: usize,
    color: Color32,
    italics: bool,
    heading: bool,
}

fn push_syntax_span(
    out: &mut Vec<SyntaxSpan>,
    start: usize,
    end: usize,
    color: Color32,
    italics: bool,
    heading: bool,
) {
    if start >= end {
        return;
    }
    if let Some(last) = out.last_mut() {
        if last.end == start
            && last.color == color
            && last.italics == italics
            && last.heading == heading
        {
            last.end = end;
            return;
        }
    }
    out.push(SyntaxSpan {
        start,
        end,
        color,
        italics,
        heading,
    });
}

fn step_utf8(s: &str, i: usize) -> usize {
    let b = s.as_bytes()[i];
    if b < 128 {
        i + 1
    } else {
        i + s[i..].chars().next().map_or(1, char::len_utf8)
    }
}

fn scan_quoted_lit(line: &str, start: usize, quote: u8) -> usize {
    let bytes = line.as_bytes();
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i = step_utf8(line, i + 1);
            continue;
        }
        if bytes[i] == quote {
            return i + 1;
        }
        i = step_utf8(line, i);
    }
    bytes.len()
}

fn scan_num_lit(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    if bytes[i] == b'0'
        && matches!(
            bytes.get(i + 1).copied(),
            Some(b'x' | b'X' | b'b' | b'B' | b'o' | b'O')
        )
    {
        i += 2;
        while i < bytes.len() && (bytes[i].is_ascii_hexdigit() || bytes[i] == b'_') {
            i += 1;
        }
        return i;
    }
    while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
        i += 1;
    }
    if bytes.get(i) == Some(&b'.') && bytes.get(i + 1).is_some_and(u8::is_ascii_digit) {
        i += 1;
        while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
            i += 1;
        }
    }
    if matches!(bytes.get(i).copied(), Some(b'e' | b'E')) {
        let mut exp = i + 1;
        if matches!(bytes.get(exp).copied(), Some(b'+' | b'-')) {
            exp += 1;
        }
        let d0 = exp;
        while exp < bytes.len() && (bytes[exp].is_ascii_digit() || bytes[exp] == b'_') {
            exp += 1;
        }
        if exp > d0 {
            i = exp;
        }
    }
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    i
}

/// True when a numeric token begins immediately after a `.` following an
/// identifier or path byte (`[A-Za-z0-9_/]`), e.g. `build/load_5.76` or
/// `build/.5`, so path/version suffixes render as plain text instead of numbers.
fn is_preceded_by_path_dot(bytes: &[u8], start: usize) -> bool {
    start >= 2
        && bytes[start - 1] == b'.'
        && (bytes[start - 2].is_ascii_alphanumeric() || matches!(bytes[start - 2], b'_' | b'/'))
}

fn tokenize_syntax_spans(
    line: &str,
    syntax: DiffSyntaxKind,
    p: theme::Palette,
    dark: bool,
) -> Vec<SyntaxSpan> {
    if line.is_empty() {
        return Vec::new();
    }
    let plain = p.text;
    let comment = p.muted;
    let keyword = p.accent;
    let string = if dark { p.green } else { theme::GREEN };
    let number = p.amber;
    let key_or_type = p.blue;
    let accent_alt = p.purple;
    let teal = p.teal;
    let punct = p
        .muted
        .lerp_to_gamma(p.text, if dark { 0.35_f32 } else { 0.28_f32 });

    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let len = bytes.len();

    match syntax {
        DiffSyntaxKind::Plain => {
            push_syntax_span(&mut out, 0, len, plain, false, false);
        }
        DiffSyntaxKind::Markdown => {
            let leading_ws = bytes
                .iter()
                .take_while(|&&b| matches!(b, b' ' | b'\t'))
                .count();
            let rest = &line[leading_ws..];
            // Markdown headings (# ...): accented bold instead of dimmed comment!
            if rest.starts_with('#') {
                let hashes = rest.bytes().take_while(|&b| b == b'#').count();
                if hashes <= 6 && rest.as_bytes().get(hashes).is_none_or(|&b| b == b' ' || b == b'\t') {
                    if leading_ws > 0 {
                        push_syntax_span(&mut out, 0, leading_ws, plain, false, false);
                    }
                    push_syntax_span(&mut out, leading_ws, len, keyword, false, true);
                    return out;
                }
            }
            if rest.starts_with("```") || rest.starts_with("~~~") {
                push_syntax_span(&mut out, 0, len, key_or_type, false, false);
                return out;
            }
            if rest.starts_with('>') {
                if leading_ws > 0 {
                    push_syntax_span(&mut out, 0, leading_ws, plain, false, false);
                }
                push_syntax_span(&mut out, leading_ws, len, teal, true, false);
                return out;
            }
            let mut i = 0_usize;
            if leading_ws > 0 {
                push_syntax_span(&mut out, 0, leading_ws, plain, false, false);
                i = leading_ws;
            }
            // List bullet marker
            if rest.starts_with("- ") || rest.starts_with("* ") || rest.starts_with("+ ") {
                push_syntax_span(&mut out, i, i + 1, keyword, false, true);
                i += 1;
            }
            while i < len {
                let b = bytes[i];
                if b == b'`' {
                    let start = i;
                    i += 1;
                    while i < len && bytes[i] != b'`' {
                        i = step_utf8(line, i);
                    }
                    if i < len && bytes[i] == b'`' {
                        i += 1;
                    }
                    push_syntax_span(&mut out, start, i, accent_alt, false, false);
                    continue;
                }
                if b == b'*' && bytes.get(i + 1) == Some(&b'*') {
                    let start = i;
                    i += 2;
                    let mut closed = false;
                    while i + 1 < len {
                        if bytes[i] == b'*' && bytes[i + 1] == b'*' {
                            i += 2;
                            closed = true;
                            break;
                        }
                        i = step_utf8(line, i);
                    }
                    if closed {
                        push_syntax_span(&mut out, start, i, keyword, false, true);
                        continue;
                    }
                    push_syntax_span(&mut out, start, start + 2, punct, false, false);
                    i = start + 2;
                    continue;
                }
                if b == b'[' {
                    if let Some(close_br) = line[i..].find("](") {
                        let link_mid = i + close_br;
                        if let Some(close_p) = line[link_mid + 2..].find(')') {
                            let end = link_mid + 2 + close_p + 1;
                            push_syntax_span(&mut out, i, link_mid + 1, key_or_type, false, false);
                            push_syntax_span(&mut out, link_mid + 1, end, teal, false, false);
                            i = end;
                            continue;
                        }
                    }
                }
                let next = step_utf8(line, i);
                push_syntax_span(&mut out, i, next, plain, false, false);
                i = next;
            }
        }
        DiffSyntaxKind::Json => {
            let mut i = 0_usize;
            while i < len {
                let b = bytes[i];
                if b == b'"' {
                    let end = scan_quoted_lit(line, i, b'"');
                    let mut look = end;
                    while look < len && matches!(bytes[look], b' ' | b'\t') {
                        look += 1;
                    }
                    let col = if bytes.get(look) == Some(&b':') {
                        key_or_type
                    } else {
                        string
                    };
                    push_syntax_span(&mut out, i, end, col, false, false);
                    i = end;
                    continue;
                }
                if b.is_ascii_digit()
                    || (b == b'-' && bytes.get(i + 1).is_some_and(u8::is_ascii_digit))
                {
                    let start = i;
                    if b == b'-' {
                        i += 1;
                    }
                    let end = scan_num_lit(bytes, i);
                    let col = if is_preceded_by_path_dot(bytes, start) {
                        plain
                    } else {
                        number
                    };
                    push_syntax_span(&mut out, start, end, col, false, false);
                    i = end;
                    continue;
                }
                if b.is_ascii_alphabetic() {
                    let start = i;
                    while i < len && bytes[i].is_ascii_alphanumeric() {
                        i += 1;
                    }
                    let w = &line[start..i];
                    let col = if matches!(w, "true" | "false" | "null") {
                        keyword
                    } else {
                        plain
                    };
                    push_syntax_span(&mut out, start, i, col, false, false);
                    continue;
                }
                let next = step_utf8(line, i);
                let col = if b.is_ascii_whitespace() { plain } else { punct };
                push_syntax_span(&mut out, i, next, col, false, false);
                i = next;
            }
        }
        DiffSyntaxKind::YamlToml => {
            let mut i = 0_usize;
            let mut at_start = true;
            while i < len {
                let b = bytes[i];
                if b.is_ascii_whitespace() {
                    let start = i;
                    while i < len && bytes[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    push_syntax_span(&mut out, start, i, plain, false, false);
                    continue;
                }
                if b == b'#' || (at_start && b == b';') {
                    push_syntax_span(&mut out, i, len, comment, true, false);
                    break;
                }
                if at_start && b == b'[' {
                    let start = i;
                    while i < len && bytes[i] != b']' {
                        i = step_utf8(line, i);
                    }
                    if i < len {
                        i += 1;
                        if bytes.get(i) == Some(&b']') {
                            i += 1;
                        }
                    }
                    push_syntax_span(&mut out, start, i, keyword, false, true);
                    at_start = false;
                    continue;
                }
                if b == b'"' || b == b'\'' {
                    let end = scan_quoted_lit(line, i, b);
                    push_syntax_span(&mut out, i, end, string, false, false);
                    i = end;
                    at_start = false;
                    continue;
                }
                if b.is_ascii_digit()
                    || (matches!(b, b'-' | b'+')
                        && bytes.get(i + 1).is_some_and(u8::is_ascii_digit))
                {
                    let start = i;
                    if matches!(b, b'-' | b'+') {
                        i += 1;
                    }
                    let end = scan_num_lit(bytes, i);
                    let col = if is_preceded_by_path_dot(bytes, start) {
                        plain
                    } else {
                        number
                    };
                    push_syntax_span(&mut out, start, end, col, false, false);
                    i = end;
                    at_start = false;
                    continue;
                }
                if b.is_ascii_alphabetic() || b == b'_' {
                    let start = i;
                    while i < len
                        && (bytes[i].is_ascii_alphanumeric()
                            || matches!(bytes[i], b'_' | b'-' | b'.'))
                    {
                        i += 1;
                    }
                    let word = &line[start..i];
                    let mut look = i;
                    while look < len && matches!(bytes[look], b' ' | b'\t') {
                        look += 1;
                    }
                    let col = if at_start && matches!(bytes.get(look), Some(b':' | b'=')) {
                        key_or_type
                    } else if matches!(word, "true" | "false" | "null" | "yes" | "no" | "~") {
                        keyword
                    } else {
                        plain
                    };
                    push_syntax_span(&mut out, start, i, col, false, false);
                    at_start = false;
                    continue;
                }
                let next = step_utf8(line, i);
                push_syntax_span(&mut out, i, next, punct, false, false);
                i = next;
                at_start = false;
            }
        }
        DiffSyntaxKind::Markup => {
            let mut i = 0_usize;
            while i < len {
                let b = bytes[i];
                if line[i..].starts_with("<!--") {
                    let end = line[i + 4..]
                        .find("-->")
                        .map(|p| i + 4 + p + 3)
                        .unwrap_or(len);
                    push_syntax_span(&mut out, i, end, comment, true, false);
                    i = end;
                    continue;
                }
                if b == b'<' {
                    let start = i;
                    i += 1;
                    if matches!(bytes.get(i), Some(b'/' | b'!' | b'?')) {
                        i += 1;
                    }
                    while i < len
                        && (bytes[i].is_ascii_alphanumeric()
                            || matches!(bytes[i], b'-' | b'_' | b':'))
                    {
                        i += 1;
                    }
                    push_syntax_span(&mut out, start, i, keyword, false, false);
                    continue;
                }
                if b == b'"' || b == b'\'' {
                    let end = scan_quoted_lit(line, i, b);
                    push_syntax_span(&mut out, i, end, string, false, false);
                    i = end;
                    continue;
                }
                if b == b'>' || (b == b'/' && bytes.get(i + 1) == Some(&b'>')) {
                    let end = if b == b'/' { i + 2 } else { i + 1 };
                    push_syntax_span(&mut out, i, end, keyword, false, false);
                    i = end;
                    continue;
                }
                if b.is_ascii_alphabetic() {
                    let start = i;
                    while i < len
                        && (bytes[i].is_ascii_alphanumeric()
                            || matches!(bytes[i], b'-' | b'_' | b':'))
                    {
                        i += 1;
                    }
                    let col = if bytes.get(i) == Some(&b'=') {
                        key_or_type
                    } else {
                        plain
                    };
                    push_syntax_span(&mut out, start, i, col, false, false);
                    continue;
                }
                let next = step_utf8(line, i);
                push_syntax_span(&mut out, i, next, plain, false, false);
                i = next;
            }
        }
        DiffSyntaxKind::Csv => {
            let mut i = 0_usize;
            while i < len {
                let b = bytes[i];
                if b == b'"' {
                    let end = scan_quoted_lit(line, i, b'"');
                    push_syntax_span(&mut out, i, end, string, false, false);
                    i = end;
                    continue;
                }
                if b == b',' || b == b'\t' {
                    push_syntax_span(&mut out, i, i + 1, punct, false, false);
                    i += 1;
                    continue;
                }
                let start = i;
                while i < len && !matches!(bytes[i], b',' | b'\t' | b'"') {
                    i = step_utf8(line, i);
                }
                let cell = line[start..i].trim();
                let is_num = !cell.is_empty()
                    && cell
                        .bytes()
                        .all(|c| c.is_ascii_digit() || matches!(c, b'.' | b'-' | b'+' | b'e' | b'E'));
                let col = if is_num { number } else { plain };
                push_syntax_span(&mut out, start, i, col, false, false);
            }
        }
        DiffSyntaxKind::Sql => {
            let mut i = 0_usize;
            while i < len {
                let b = bytes[i];
                if b == b'-' && bytes.get(i + 1) == Some(&b'-') {
                    push_syntax_span(&mut out, i, len, comment, true, false);
                    break;
                }
                if b == b'\'' || b == b'"' {
                    let end = scan_quoted_lit(line, i, b);
                    push_syntax_span(&mut out, i, end, string, false, false);
                    i = end;
                    continue;
                }
                if b.is_ascii_digit() {
                    let end = scan_num_lit(bytes, i);
                    let col = if is_preceded_by_path_dot(bytes, i) {
                        plain
                    } else {
                        number
                    };
                    push_syntax_span(&mut out, i, end, col, false, false);
                    i = end;
                    continue;
                }
                if b.is_ascii_alphabetic() || b == b'_' {
                    let start = i;
                    while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                        i += 1;
                    }
                    let up = line[start..i].to_ascii_uppercase();
                    let col = if matches!(
                        up.as_str(),
                        "SELECT"
                            | "FROM"
                            | "WHERE"
                            | "JOIN"
                            | "LEFT"
                            | "RIGHT"
                            | "INNER"
                            | "OUTER"
                            | "ON"
                            | "AS"
                            | "AND"
                            | "OR"
                            | "NOT"
                            | "IN"
                            | "IS"
                            | "NULL"
                            | "INSERT"
                            | "INTO"
                            | "VALUES"
                            | "UPDATE"
                            | "SET"
                            | "DELETE"
                            | "CREATE"
                            | "ALTER"
                            | "DROP"
                            | "TABLE"
                            | "INDEX"
                            | "VIEW"
                            | "GROUP"
                            | "ORDER"
                            | "BY"
                            | "LIMIT"
                            | "HAVING"
                            | "UNION"
                            | "DISTINCT"
                            | "CASE"
                            | "WHEN"
                            | "THEN"
                            | "ELSE"
                            | "END"
                    ) {
                        keyword
                    } else {
                        plain
                    };
                    push_syntax_span(&mut out, start, i, col, false, false);
                    continue;
                }
                let next = step_utf8(line, i);
                let col = if b.is_ascii_whitespace() { plain } else { punct };
                push_syntax_span(&mut out, i, next, col, false, false);
                i = next;
            }
        }
        DiffSyntaxKind::HashScript => {
            let mut i = 0_usize;
            while i < len {
                let b = bytes[i];
                if b == b'#' {
                    push_syntax_span(&mut out, i, len, comment, true, false);
                    break;
                }
                if b == b'"' || b == b'\'' {
                    let end = scan_quoted_lit(line, i, b);
                    push_syntax_span(&mut out, i, end, string, false, false);
                    i = end;
                    continue;
                }
                if b == b'@' {
                    let start = i;
                    i += 1;
                    while i < len
                        && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'.'))
                    {
                        i += 1;
                    }
                    push_syntax_span(&mut out, start, i, accent_alt, false, false);
                    continue;
                }
                if b.is_ascii_digit() {
                    let end = scan_num_lit(bytes, i);
                    let col = if is_preceded_by_path_dot(bytes, i) {
                        plain
                    } else {
                        number
                    };
                    push_syntax_span(&mut out, i, end, col, false, false);
                    i = end;
                    continue;
                }
                if b.is_ascii_alphabetic() || b == b'_' {
                    let start = i;
                    while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                        i += 1;
                    }
                    let w = &line[start..i];
                    let col = if matches!(
                        w,
                        "def" | "class"
                            | "import"
                            | "from"
                            | "as"
                            | "return"
                            | "yield"
                            | "if"
                            | "elif"
                            | "else"
                            | "for"
                            | "while"
                            | "in"
                            | "not"
                            | "and"
                            | "or"
                            | "is"
                            | "with"
                            | "try"
                            | "except"
                            | "finally"
                            | "raise"
                            | "pass"
                            | "break"
                            | "continue"
                            | "lambda"
                            | "async"
                            | "await"
                            | "None"
                            | "True"
                            | "False"
                            | "function"
                            | "local"
                            | "export"
                            | "then"
                            | "fi"
                            | "do"
                            | "done"
                            | "case"
                            | "esac"
                            | "end"
                            | "module"
                            | "require"
                    ) {
                        keyword
                    } else if w.len() >= 2
                        && w.as_bytes()[0].is_ascii_uppercase()
                        && w.as_bytes().iter().any(u8::is_ascii_lowercase)
                    {
                        key_or_type
                    } else {
                        plain
                    };
                    push_syntax_span(&mut out, start, i, col, false, false);
                    continue;
                }
                let next = step_utf8(line, i);
                let col = if b.is_ascii_whitespace() { plain } else { punct };
                push_syntax_span(&mut out, i, next, col, false, false);
                i = next;
            }
        }
        DiffSyntaxKind::CStyle => {
            let mut i = 0_usize;
            let mut at_start = true;
            while i < len {
                let b = bytes[i];
                if b.is_ascii_whitespace() {
                    let start = i;
                    while i < len && bytes[i].is_ascii_whitespace() {
                        i += 1;
                    }
                    push_syntax_span(&mut out, start, i, plain, false, false);
                    continue;
                }
                if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
                    push_syntax_span(&mut out, i, len, comment, true, false);
                    break;
                }
                if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    let start = i;
                    i += 2;
                    while i < len {
                        if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                            i += 2;
                            break;
                        }
                        i = step_utf8(line, i);
                    }
                    push_syntax_span(&mut out, start, i, comment, true, false);
                    at_start = false;
                    continue;
                }
                if at_start && b == b'#' {
                    let start = i;
                    i += 1;
                    while i < len
                        && (bytes[i].is_ascii_alphanumeric() || matches!(bytes[i], b'_' | b'!'))
                    {
                        i += 1;
                    }
                    push_syntax_span(&mut out, start, i, accent_alt, false, false);
                    at_start = false;
                    continue;
                }
                if b == b'"' {
                    let end = scan_quoted_lit(line, i, b'"');
                    push_syntax_span(&mut out, i, end, string, false, false);
                    i = end;
                    at_start = false;
                    continue;
                }
                if b.is_ascii_digit() {
                    let end = scan_num_lit(bytes, i);
                    let col = if is_preceded_by_path_dot(bytes, i) {
                        plain
                    } else {
                        number
                    };
                    push_syntax_span(&mut out, i, end, col, false, false);
                    i = end;
                    at_start = false;
                    continue;
                }
                if b.is_ascii_alphabetic() || b == b'_' {
                    let start = i;
                    while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                        i += 1;
                    }
                    let w = &line[start..i];
                    let col = if matches!(
                        w,
                        "fn" | "pub"
                            | "let"
                            | "mut"
                            | "const"
                            | "static"
                            | "struct"
                            | "enum"
                            | "impl"
                            | "trait"
                            | "type"
                            | "use"
                            | "mod"
                            | "match"
                            | "if"
                            | "else"
                            | "for"
                            | "while"
                            | "loop"
                            | "return"
                            | "break"
                            | "continue"
                            | "async"
                            | "await"
                            | "move"
                            | "where"
                            | "unsafe"
                            | "extern"
                            | "crate"
                            | "self"
                            | "super"
                            | "true"
                            | "false"
                            | "function"
                            | "var"
                            | "class"
                            | "interface"
                            | "export"
                            | "import"
                            | "from"
                            | "default"
                            | "new"
                            | "this"
                            | "switch"
                            | "case"
                            | "try"
                            | "catch"
                            | "finally"
                            | "throw"
                            | "void"
                            | "null"
                            | "undefined"
                            | "func"
                            | "package"
                            | "defer"
                            | "go"
                            | "chan"
                            | "select"
                            | "template"
                            | "namespace"
                            | "public"
                            | "private"
                            | "protected"
                            | "override"
                            | "final"
                            | "auto"
                    ) {
                        keyword
                    } else if matches!(
                        w,
                        "u8" | "u16"
                            | "u32"
                            | "u64"
                            | "u128"
                            | "usize"
                            | "i8"
                            | "i16"
                            | "i32"
                            | "i64"
                            | "i128"
                            | "isize"
                            | "f32"
                            | "f64"
                            | "bool"
                            | "str"
                            | "char"
                            | "int"
                            | "float"
                            | "double"
                            | "Self"
                            | "String"
                            | "Vec"
                            | "Option"
                            | "Result"
                    ) || (w.len() >= 2
                        && w.as_bytes()[0].is_ascii_uppercase()
                        && w.as_bytes().iter().any(u8::is_ascii_lowercase))
                    {
                        key_or_type
                    } else {
                        plain
                    };
                    push_syntax_span(&mut out, start, i, col, false, false);
                    at_start = false;
                    continue;
                }
                let next = step_utf8(line, i);
                push_syntax_span(&mut out, i, next, punct, false, false);
                i = next;
                at_start = false;
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub(super) fn build_rich_diff_job(
    clipped: &str,
    slice_range: Range<usize>,
    syntax: DiffSyntaxKind,
    font_id: FontId,
    row_bg: Color32,
    word_diff_bg: Option<Color32>,
    inline_ranges: &[Range<usize>],
    row_matches: &[DiffMatch],
    first_match_global_idx: usize,
    active_match: usize,
    side_filter: Option<u8>,
    force_italic: bool,
    show_truncated_badge: bool,
    omitted_bytes: usize,
    p: theme::Palette,
    dark: bool,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob {
        halign: Align::LEFT,
        ..Default::default()
    };
    job.wrap.max_width = f32::INFINITY;

    let s0 = slice_range.start.min(clipped.len());
    let s1 = slice_range.end.min(clipped.len());
    if s0 < s1 && clipped.is_char_boundary(s0) && clipped.is_char_boundary(s1) {
        let syn_spans = if force_italic {
            vec![SyntaxSpan {
                start: 0,
                end: clipped.len(),
                color: p.muted,
                italics: true,
                heading: false,
            }]
        } else {
            tokenize_syntax_spans(clipped, syntax, p, dark)
        };

        let mut breaks: Vec<usize> = Vec::with_capacity(syn_spans.len() * 2 + 8);
        breaks.push(s0);
        breaks.push(s1);
        for sp in &syn_spans {
            if sp.end > s0 && sp.start < s1 {
                breaks.push(sp.start.max(s0));
                breaks.push(sp.end.min(s1));
            }
        }
        if word_diff_bg.is_some() {
            for wd in inline_ranges {
                if wd.end > s0 && wd.start < s1 {
                    breaks.push(wd.start.max(s0));
                    breaks.push(wd.end.min(s1));
                }
            }
        }
        for m in row_matches {
            if side_filter.is_some_and(|sf| m.side != sf) {
                continue;
            }
            if m.end > s0 && m.start < s1 {
                breaks.push(m.start.max(s0));
                breaks.push(m.end.min(s1));
            }
        }
        breaks.sort_unstable();
        breaks.dedup();

        let mut syn_cursor = 0_usize;
        for w in breaks.windows(2) {
            let a = w[0];
            let b = w[1];
            if a >= b || !clipped.is_char_boundary(a) || !clipped.is_char_boundary(b) {
                continue;
            }
            while syn_cursor < syn_spans.len() && syn_spans[syn_cursor].end <= a {
                syn_cursor += 1;
            }
            let (base_col, sp_italic, sp_heading) = syn_spans
                .get(syn_cursor)
                .filter(|sp| sp.start <= a && a < sp.end)
                .map_or((p.text, force_italic, false), |sp| {
                    (sp.color, sp.italics || force_italic, sp.heading)
                });

            let mut match_hit: Option<bool> = None;
            for (local_i, m) in row_matches.iter().enumerate() {
                if side_filter.is_some_and(|sf| m.side != sf) {
                    continue;
                }
                if m.start <= a && a < m.end {
                    let is_act = first_match_global_idx + local_i == active_match;
                    match_hit = Some(match_hit.unwrap_or(false) || is_act);
                }
            }

            let in_word_diff = word_diff_bg.is_some()
                && inline_ranges.iter().any(|r| r.start <= a && a < r.end);

            let (fg, bg, expand_bg) = if let Some(is_act) = match_hit {
                let mbg = if is_act {
                    p.amber
                } else {
                    p.amber
                        .gamma_multiply(if dark { 0.30_f32 } else { 0.34_f32 })
                };
                let mfg = if is_act {
                    p.ink_on(Color32::from_rgb(18, 18, 16), mbg)
                } else {
                    p.ink_on(p.text, mbg)
                };
                (mfg, mbg, 1.25_f32)
            } else if in_word_diff {
                let wbg = word_diff_bg.unwrap_or(row_bg);
                (p.ink_on(base_col, wbg), wbg, 1.0_f32)
            } else {
                (p.ink_on(base_col, row_bg), Color32::TRANSPARENT, 0.0_f32)
            };

            let seg_font = if sp_heading {
                FontId::new(font_id.size, theme::font_mono_bold())
            } else {
                font_id.clone()
            };

            job.append(
                &clipped[a..b],
                0.0_f32,
                egui::TextFormat {
                    font_id: seg_font,
                    color: fg,
                    italics: sp_italic,
                    background: bg,
                    expand_bg,
                    ..Default::default()
                },
            );
        }
    }

    if show_truncated_badge && omitted_bytes > 0 {
        let badge_bg = p
            .amber
            .gamma_multiply(if dark { 0.22_f32 } else { 0.14_f32 });
        let badge_fg = p.ink_on(p.amber, badge_bg);
        job.append(
            "  ",
            0.0_f32,
            egui::TextFormat {
                font_id: font_id.clone(),
                color: p.muted,
                ..Default::default()
            },
        );
        job.append(
            &format!("… (+{} B)", format_usize(omitted_bytes)),
            0.0_f32,
            egui::TextFormat {
                font_id: FontId::new((font_id.size - 1.5_f32).max(10.5_f32), theme::font_mono_bold()),
                color: badge_fg,
                background: badge_bg,
                expand_bg: 1.5_f32,
                ..Default::default()
            },
        );
    }

    job
}
