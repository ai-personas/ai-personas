//! Code / HDL / SPICE / text bounded hash-Myers diff and symbol extractor engine.

use super::super::{CodeDeltaData, CodeHunkLine, DeltaKey, DeltaResult, DeltaVisual};
use super::{
    binary_summary_result, decode_text, finish_result, format_line_delta_badge, media_base_lc,
    plural, truncate_str, DeltaComputeContext, DeltaEngine, CHIP_ADD, CHIP_DEL, CHIP_INFO,
    CHIP_MUTED,
};
use crate::desktop::renderers::probe::FileProbe;
use std::collections::HashSet;

pub(super) const CAP_CODE: u64 = 4 * 1024 * 1024;
const MYERS_MAX_D: usize = 2048;
const CODE_HUNK_CONTEXT: usize = 2;
const CODE_MAX_HUNK_LINES: usize = 180;
const CODE_MAX_LINE_CHARS: usize = 240;
const MAX_CHANGED_SYMBOLS: usize = 8;

pub struct CodeDeltaEngine;

fn is_opaque_binary_format(probe: &FileProbe) -> bool {
    let fmt = probe.format_id.as_str();
    let ext = probe.ext.as_str();
    let mime = media_base_lc(&probe.declared_mime);
    matches!(
        fmt,
        "pdf"
            | "glb"
            | "dwg"
            | "blend"
            | "parquet"
            | "hdf5"
            | "sqlite"
            | "wasm"
            | "bin"
            | "psd"
            | "avif"
            | "heic"
            | "wav"
            | "mp3"
            | "ogg"
            | "opus"
            | "flac"
            | "m4a"
            | "aac"
            | "mid"
            | "mp4"
            | "m4v"
            | "mkv"
            | "webm"
            | "mov"
            | "avi"
            | "video"
            | "otf"
            | "ttf"
            | "ttc"
            | "woff"
            | "woff2"
            | "tar"
            | "gz"
            | "bz2"
            | "xz"
            | "zst"
            | "7z"
            | "rar"
            | "archive"
    ) || matches!(
        ext,
        "npy" | "npz" | "pt" | "pth" | "onnx" | "safetensors" | "arrow" | "o" | "a" | "elf"
    ) || mime.starts_with("audio/")
        || mime.starts_with("video/")
        || matches!(
            mime.as_str(),
            "application/pdf"
                | "application/wasm"
                | "application/gzip"
                | "application/x-tar"
                | "application/vnd.sqlite3"
                | "application/x-sqlite3"
                | "application/octet-stream"
        )
}

impl DeltaEngine for CodeDeltaEngine {
    fn id(&self) -> &'static str {
        "delta.code"
    }

    fn score(&self, probe: &FileProbe) -> Option<i16> {
        if probe.is_text && !is_opaque_binary_format(probe) {
            Some(50)
        } else {
            None
        }
    }

    fn max_bytes(&self, _probe: &FileProbe) -> u64 {
        CAP_CODE
    }

    fn compute(&self, ctx: &DeltaComputeContext<'_>) -> DeltaResult {
        compute_code_result(
            ctx.key,
            ctx.prev_bytes.as_deref(),
            &ctx.curr_bytes,
            ctx.prev_len,
            ctx.curr_len,
        )
    }
}

#[derive(Clone, Copy, Debug)]
enum EditOp {
    Equal(usize, usize),
    Delete(usize),
    Insert(usize),
}

pub(super) struct LineDiffSummary {
    pub(super) added_lines: usize,
    pub(super) removed_lines: usize,
    pub(super) hunks: Vec<CodeHunkLine>,
    pub(super) truncated: bool,
    pub(super) changed_old_indices: Vec<usize>,
    pub(super) changed_new_indices: Vec<usize>,
}

pub(super) fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn split_lines_cr(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    text.lines()
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect()
}

fn compute_edit_script(a: &[&str], b: &[&str]) -> Vec<EditOp> {
    let ha: Vec<u64> = a.iter().map(|s| fnv1a64(s.as_bytes())).collect();
    let hb: Vec<u64> = b.iter().map(|s| fnv1a64(s.as_bytes())).collect();

    let min_len = a.len().min(b.len());
    let mut prefix = 0usize;
    while prefix < min_len && ha[prefix] == hb[prefix] && a[prefix] == b[prefix] {
        prefix += 1;
    }

    let mut suffix = 0usize;
    let rem_min = min_len - prefix;
    while suffix < rem_min {
        let ai = a.len() - 1 - suffix;
        let bi = b.len() - 1 - suffix;
        if ha[ai] == hb[bi] && a[ai] == b[bi] {
            suffix += 1;
        } else {
            break;
        }
    }

    let mid_a = &a[prefix..a.len() - suffix];
    let mid_b = &b[prefix..b.len() - suffix];
    let mid_ha = &ha[prefix..a.len() - suffix];
    let mid_hb = &hb[prefix..b.len() - suffix];

    let mut ops = Vec::with_capacity(a.len().max(b.len()) + 16);
    for i in 0..prefix {
        ops.push(EditOp::Equal(i, i));
    }

    if mid_a.is_empty() {
        for j in 0..mid_b.len() {
            ops.push(EditOp::Insert(prefix + j));
        }
    } else if mid_b.is_empty() {
        for i in 0..mid_a.len() {
            ops.push(EditOp::Delete(prefix + i));
        }
    } else if let Some(mid_ops) = myers_diff_bounded(mid_a, mid_b, mid_ha, mid_hb, MYERS_MAX_D) {
        for op in mid_ops {
            match op {
                EditOp::Equal(i, j) => ops.push(EditOp::Equal(prefix + i, prefix + j)),
                EditOp::Delete(i) => ops.push(EditOp::Delete(prefix + i)),
                EditOp::Insert(j) => ops.push(EditOp::Insert(prefix + j)),
            }
        }
    } else {
        // Fallback when edit distance exceeds D_max = 2048: O(N + M) replacement block.
        for i in 0..mid_a.len() {
            ops.push(EditOp::Delete(prefix + i));
        }
        for j in 0..mid_b.len() {
            ops.push(EditOp::Insert(prefix + j));
        }
    }

    let a_suf_start = a.len() - suffix;
    let b_suf_start = b.len() - suffix;
    for k in 0..suffix {
        ops.push(EditOp::Equal(a_suf_start + k, b_suf_start + k));
    }

    ops
}

fn myers_diff_bounded(
    a: &[&str],
    b: &[&str],
    ha: &[u64],
    hb: &[u64],
    d_cap: usize,
) -> Option<Vec<EditOp>> {
    let n = a.len();
    let m = b.len();
    let max_d = d_cap.min(n + m);
    let offset = max_d as isize;
    let mut v = vec![-1isize; 2 * max_d + 1];
    let mut trace: Vec<Vec<isize>> = Vec::with_capacity(max_d.min(128) + 1);
    let mut found_d: Option<usize> = None;

    'outer: for d in 0..=max_d {
        let lo = (offset - d as isize) as usize;
        let hi = (offset + d as isize) as usize;
        trace.push(v[lo..=hi].to_vec());

        let d_i = d as isize;
        let mut k = -d_i;
        while k <= d_i {
            let ki = (k + offset) as usize;
            let start_x = if d == 0 {
                0isize
            } else {
                let down_x = if k < d_i {
                    let cx = v[ki + 1];
                    if cx >= 0 && cx - k <= m as isize {
                        cx
                    } else {
                        -1
                    }
                } else {
                    -1
                };
                let right_x = if k > -d_i {
                    let px = v[ki - 1];
                    if px >= 0 && px + 1 <= n as isize {
                        px + 1
                    } else {
                        -1
                    }
                } else {
                    -1
                };
                down_x.max(right_x)
            };

            if start_x < 0 {
                v[ki] = -1;
                k += 2;
                continue;
            }

            let mut x = start_x as usize;
            let mut y = (start_x - k) as usize;
            while x < n && y < m && ha[x] == hb[y] && a[x] == b[y] {
                x += 1;
                y += 1;
            }
            v[ki] = x as isize;
            if x == n && y == m {
                found_d = Some(d);
                break 'outer;
            }
            k += 2;
        }
    }

    let d_end = found_d?;
    let mut rev_ops = Vec::with_capacity(n.max(m) + d_end);
    let mut x = n;
    let mut y = m;

    for d in (0..=d_end).rev() {
        if d == 0 {
            while x > 0 && y > 0 {
                x -= 1;
                y -= 1;
                rev_ops.push(EditOp::Equal(x, y));
            }
            break;
        }
        let d_i = d as isize;
        let prev_v = &trace[d];
        let get_prev = |diag: isize| -> isize { prev_v[(diag + d_i) as usize] };
        let k = x as isize - y as isize;

        let down_x = if k < d_i {
            let cx = get_prev(k + 1);
            if cx >= 0 && cx - k <= m as isize {
                cx
            } else {
                -1
            }
        } else {
            -1
        };
        let right_x = if k > -d_i {
            let px = get_prev(k - 1);
            if px >= 0 && px + 1 <= n as isize {
                px + 1
            } else {
                -1
            }
        } else {
            -1
        };

        let prev_k = if down_x >= right_x { k + 1 } else { k - 1 };
        let prev_x = get_prev(prev_k) as usize;
        let prev_y = (prev_x as isize - prev_k) as usize;

        while x > prev_x && y > prev_y {
            x -= 1;
            y -= 1;
            rev_ops.push(EditOp::Equal(x, y));
        }

        if x == prev_x {
            y -= 1;
            rev_ops.push(EditOp::Insert(y));
        } else {
            x -= 1;
            rev_ops.push(EditOp::Delete(x));
        }
    }

    rev_ops.reverse();
    Some(rev_ops)
}

pub(super) fn diff_lines_structured(prev_text: &str, curr_text: &str) -> LineDiffSummary {
    let a = split_lines_cr(prev_text);
    let b = split_lines_cr(curr_text);
    let ops = compute_edit_script(&a, &b);

    let mut added_lines = 0usize;
    let mut removed_lines = 0usize;
    let mut changed_old_indices = Vec::new();
    let mut changed_new_indices = Vec::new();
    let mut change_positions = Vec::new();

    for (idx, op) in ops.iter().enumerate() {
        match *op {
            EditOp::Equal(_, _) => {}
            EditOp::Delete(i) => {
                removed_lines += 1;
                changed_old_indices.push(i);
                change_positions.push(idx);
            }
            EditOp::Insert(j) => {
                added_lines += 1;
                changed_new_indices.push(j);
                change_positions.push(idx);
            }
        }
    }

    // Build merged hunk windows with CODE_HUNK_CONTEXT lines of context.
    let mut windows: Vec<(usize, usize)> = Vec::new();
    for pos in change_positions {
        let start = pos.saturating_sub(CODE_HUNK_CONTEXT);
        let end = (pos + CODE_HUNK_CONTEXT + 1).min(ops.len());
        if let Some(last) = windows.last_mut() {
            if start <= last.1.saturating_add(1) {
                last.1 = last.1.max(end);
                continue;
            }
        }
        windows.push((start, end));
    }

    let mut hunks = Vec::new();
    let mut truncated = false;
    'windows: for (start, end) in windows {
        for op in &ops[start..end] {
            if hunks.len() >= CODE_MAX_HUNK_LINES {
                truncated = true;
                break 'windows;
            }
            let line = match *op {
                EditOp::Equal(i, j) => CodeHunkLine {
                    kind: 0,
                    old_line: Some((i + 1) as u32),
                    new_line: Some((j + 1) as u32),
                    text: truncate_str(b[j], CODE_MAX_LINE_CHARS),
                },
                EditOp::Delete(i) => CodeHunkLine {
                    kind: -1,
                    old_line: Some((i + 1) as u32),
                    new_line: None,
                    text: truncate_str(a[i], CODE_MAX_LINE_CHARS),
                },
                EditOp::Insert(j) => CodeHunkLine {
                    kind: 1,
                    old_line: None,
                    new_line: Some((j + 1) as u32),
                    text: truncate_str(b[j], CODE_MAX_LINE_CHARS),
                },
            };
            hunks.push(line);
        }
    }

    LineDiffSummary {
        added_lines,
        removed_lines,
        hunks,
        truncated,
        changed_old_indices,
        changed_new_indices,
    }
}

pub(super) fn extract_symbol_from_line(line: &str) -> Option<String> {
    let t = line.trim_start();
    if t.is_empty()
        || t.starts_with("//")
        || t.starts_with('#')
        || t.starts_with('*')
        || t.starts_with("--")
    {
        return None;
    }

    // SPICE: .subckt NAME ... / .model NAME ...
    let lc = t.to_ascii_lowercase();
    for spice_kw in [".subckt ", ".model "] {
        if lc.starts_with(spice_kw) {
            let rest = t[spice_kw.len()..].trim_start();
            return take_ident(rest);
        }
    }

    // Strip leading visibility / modifier keywords iteratively.
    let mut cur = t;
    loop {
        let next = strip_leading_modifier(cur);
        if next.len() == cur.len() {
            break;
        }
        cur = next.trim_start();
    }

    for kw in [
        "def ",
        "class ",
        "fn ",
        "struct ",
        "enum ",
        "trait ",
        "mod ",
        "module ",
        "interface ",
        "package ",
        "entity ",
        "architecture ",
        "function ",
        "func ",
        "subroutine ",
    ] {
        if let Some(rest) = strip_ascii_prefix_ci(cur, kw) {
            return take_ident(rest.trim_start());
        }
    }

    // Rust `impl<T> TypeName` or `impl Trait for TypeName`
    if let Some(rest) = cur.strip_prefix("impl") {
        if rest.starts_with([' ', '<']) {
            let mut r = rest.trim_start();
            if r.starts_with('<') {
                if let Some(close) = r.find('>') {
                    r = r[close + 1..].trim_start();
                }
            }
            if let Some((_, after_for)) = r.split_once(" for ") {
                let mut target = after_for.trim_start();
                while let Some(stripped) = target
                    .strip_prefix('&')
                    .or_else(|| target.strip_prefix("mut "))
                {
                    target = stripped.trim_start();
                    if let Some(after_tick) = target.strip_prefix('\'') {
                        let skip = after_tick
                            .bytes()
                            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                            .count();
                        target = after_tick[skip..].trim_start();
                    }
                }
                if let Some(name) = take_ident(target) {
                    return Some(name);
                }
            }
            if let Some(name) = take_ident(r) {
                return Some(name);
            }
        }
    }

    None
}

fn strip_leading_modifier(s: &str) -> &str {
    for prefix in [
        "pub(crate) ",
        "pub(super) ",
        "pub(in ",
        "pub ",
        "async ",
        "unsafe ",
        "extern \"C\" ",
        "extern ",
        "export default ",
        "export ",
        "static ",
        "inline ",
        "virtual ",
        "const ",
        "private ",
        "protected ",
        "public ",
        "override ",
        "final ",
    ] {
        if prefix == "pub(in " {
            if let Some(rest) = s.strip_prefix("pub(in ") {
                if let Some(close) = rest.find(')') {
                    return &rest[close + 1..];
                }
            }
        } else if let Some(rest) = s.strip_prefix(prefix) {
            return rest;
        }
    }
    s
}

fn strip_ascii_prefix_ci<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
    if s.len() < kw.len() || !s.is_char_boundary(kw.len()) {
        return None;
    }
    if s[..kw.len()].eq_ignore_ascii_case(kw) {
        Some(&s[kw.len()..])
    } else {
        None
    }
}

fn take_ident(s: &str) -> Option<String> {
    let mut end = 0usize;
    for (idx, ch) in s.char_indices() {
        if idx == 0 {
            if ch.is_ascii_alphabetic() || ch == '_' {
                end = ch.len_utf8();
            } else {
                return None;
            }
        } else if ch.is_ascii_alphanumeric() || ch == '_' || ch == '$' {
            end = idx + ch.len_utf8();
        } else {
            break;
        }
    }
    if end == 0 {
        None
    } else {
        Some(s[..end].to_owned())
    }
}

fn push_symbol(symbols: &mut Vec<String>, seen: &mut HashSet<String>, sym: String) {
    if symbols.len() < MAX_CHANGED_SYMBOLS && seen.insert(sym.clone()) {
        symbols.push(sym);
    }
}

fn collect_changed_symbols(
    a: &[&str],
    b: &[&str],
    old_changed: &[usize],
    new_changed: &[usize],
) -> Vec<String> {
    let mut symbols = Vec::new();
    let mut seen = HashSet::new();

    // First look on and immediately above newly inserted / modified lines.
    for &idx in new_changed {
        if symbols.len() >= MAX_CHANGED_SYMBOLS {
            break;
        }
        if let Some(sym) = extract_symbol_from_line(b[idx]) {
            push_symbol(&mut symbols, &mut seen, sym);
            continue;
        }
        let search_start = idx.saturating_sub(80);
        for back in (search_start..idx).rev() {
            if let Some(sym) = extract_symbol_from_line(b[back]) {
                push_symbol(&mut symbols, &mut seen, sym);
                break;
            }
        }
    }

    // Also inspect deleted lines for removed or edited symbols.
    for &idx in old_changed {
        if symbols.len() >= MAX_CHANGED_SYMBOLS {
            break;
        }
        if let Some(sym) = extract_symbol_from_line(a[idx]) {
            push_symbol(&mut symbols, &mut seen, sym);
            continue;
        }
        let search_start = idx.saturating_sub(80);
        for back in (search_start..idx).rev() {
            if let Some(sym) = extract_symbol_from_line(a[back]) {
                push_symbol(&mut symbols, &mut seen, sym);
                break;
            }
        }
    }

    symbols
}

pub(super) fn build_code_delta(prev_bytes: Option<&[u8]>, curr_bytes: &[u8]) -> Option<CodeDeltaData> {
    let curr_text = decode_text(curr_bytes)?;
    let prev_text = match prev_bytes {
        Some(bytes) => decode_text(bytes)?,
        None => String::new(),
    };

    let diff = diff_lines_structured(&prev_text, &curr_text);
    let a = split_lines_cr(&prev_text);
    let b = split_lines_cr(&curr_text);
    let changed_symbols =
        collect_changed_symbols(&a, &b, &diff.changed_old_indices, &diff.changed_new_indices);

    Some(CodeDeltaData {
        added_lines: diff.added_lines,
        removed_lines: diff.removed_lines,
        changed_symbols,
        hunks: diff.hunks,
        truncated: diff.truncated,
    })
}

pub(super) fn compute_code_result(
    key: &DeltaKey,
    prev_bytes: Option<&[u8]>,
    curr_bytes: &[u8],
    prev_len: Option<u64>,
    curr_len: u64,
) -> DeltaResult {
    let Some(data) = build_code_delta(prev_bytes, curr_bytes) else {
        return binary_summary_result(key, prev_len, curr_len, None);
    };

    let line_badge = format_line_delta_badge(data.added_lines, data.removed_lines);
    let headline = if !data.changed_symbols.is_empty() {
        let preview_syms = data
            .changed_symbols
            .iter()
            .take(3)
            .cloned()
            .collect::<Vec<_>>()
            .join(", ");
        if line_badge.is_empty() {
            preview_syms
        } else {
            format!("{line_badge} \u{00b7} {preview_syms}")
        }
    } else if !line_badge.is_empty() {
        line_badge
    } else {
        "Whitespace / encoding update".to_owned()
    };

    let mut chips = Vec::new();
    if data.added_lines > 0 {
        chips.push((format!("+{}", data.added_lines), CHIP_ADD));
    }
    if data.removed_lines > 0 {
        chips.push((format!("\u{2212}{}", data.removed_lines), CHIP_DEL));
    }
    if !data.changed_symbols.is_empty() {
        chips.push((
            format!(
                "{} {}",
                data.changed_symbols.len(),
                plural(data.changed_symbols.len(), "symbol", "symbols")
            ),
            CHIP_INFO,
        ));
    }
    if chips.is_empty() {
        chips.push(("Text".to_owned(), CHIP_MUTED));
    }

    finish_result(key.clone(), headline, chips, DeltaVisual::Code(data))
}
