//! Unified and Git diff / patch data types, sniffer, and parser.

use super::MAX_DISPLAY_LINE_BYTES;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffFileStatus {
    Modified,
    Added,
    Deleted,
    Renamed,
    Binary,
}

impl DiffFileStatus {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Modified => "MOD",
            Self::Added => "NEW",
            Self::Deleted => "DEL",
            Self::Renamed => "REN",
            Self::Binary => "BIN",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffLineKind {
    Context,
    Added,
    Removed,
    Meta,
}

#[derive(Clone, Debug)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub text: String,
}

#[derive(Clone, Debug)]
pub struct DiffHunk {
    pub header: String,
    pub section_heading: String,
    pub lines: Vec<DiffLine>,
}

#[derive(Clone, Debug)]
pub struct DiffFile {
    pub old_path: String,
    pub new_path: String,
    pub display_path: String,
    pub status: DiffFileStatus,
    pub meta_lines: Vec<String>,
    pub hunks: Vec<DiffHunk>,
    pub added: usize,
    pub removed: usize,
}

#[derive(Clone, Debug, Default)]
pub struct ParsedDiff {
    pub preamble: Vec<String>,
    pub files: Vec<DiffFile>,
    pub total_added: usize,
    pub total_removed: usize,
    pub max_old_line: usize,
    pub max_new_line: usize,
    pub max_line_cols: usize,
}

/// Content sniffer for unified and git diffs/patches.
pub fn is_unified_diff(text: &str) -> bool {
    let mut saw_old_hdr = false;
    let mut saw_new_hdr = false;
    let mut saw_hunk = false;
    let mut saw_hunk_body = false;

    for raw in text.lines().take(200) {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if line.starts_with("diff --git ") {
            return true;
        }
        if !saw_hunk {
            if line.starts_with("--- ") && line.len() > 4 {
                saw_old_hdr = true;
            } else if saw_old_hdr && line.starts_with("+++ ") && line.len() > 4 {
                saw_new_hdr = true;
            } else if parse_hunk_header(line).is_some() {
                saw_hunk = true;
                if saw_old_hdr && saw_new_hdr {
                    return true;
                }
            }
        } else if line.starts_with('+') || line.starts_with('-') || line.starts_with(' ') {
            saw_hunk_body = true;
            break;
        }
    }
    saw_hunk && saw_hunk_body
}

/// Parse a unified or git diff/patch into structured files and hunks.
pub fn parse(source: &str) -> ParsedDiff {
    let mut parsed = ParsedDiff::default();
    let mut cur_file: Option<DiffFile> = None;
    let mut cur_hunk: Option<DiffHunk> = None;
    let mut cur_old = 0_usize;
    let mut cur_new = 0_usize;
    let mut rem_old = 0_usize;
    let mut rem_new = 0_usize;

    let flush_hunk = |cur_file: &mut Option<DiffFile>, cur_hunk: &mut Option<DiffHunk>| {
        if let Some(hunk) = cur_hunk.take() {
            if let Some(file) = cur_file.as_mut() {
                file.hunks.push(hunk);
            }
        }
    };

    let flush_file = |parsed: &mut ParsedDiff,
                      cur_file: &mut Option<DiffFile>,
                      cur_hunk: &mut Option<DiffHunk>| {
        flush_hunk(cur_file, cur_hunk);
        if let Some(mut file) = cur_file.take() {
            finalize_file(&mut file);
            parsed.total_added = parsed.total_added.saturating_add(file.added);
            parsed.total_removed = parsed.total_removed.saturating_add(file.removed);
            parsed.files.push(file);
        }
    };

    for raw in source.lines() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);

        // New git diff section always starts a fresh file entry
        if let Some(rest) = line.strip_prefix("diff --git ") {
            flush_file(&mut parsed, &mut cur_file, &mut cur_hunk);
            rem_old = 0;
            rem_new = 0;
            let (old_p, new_p) = parse_git_diff_paths(rest);
            let display = choose_display_path(&old_p, &new_p);
            cur_file = Some(DiffFile {
                old_path: old_p,
                new_path: new_p,
                display_path: display,
                status: DiffFileStatus::Modified,
                meta_lines: Vec::new(),
                hunks: Vec::new(),
                added: 0,
                removed: 0,
            });
            continue;
        }

        // Valid hunk header starts a new hunk (even if previous hunk counts were slightly off)
        if let Some(hdr) = parse_hunk_header(line) {
            flush_hunk(&mut cur_file, &mut cur_hunk);
            if cur_file.is_none() {
                cur_file = Some(DiffFile {
                    old_path: String::new(),
                    new_path: String::new(),
                    display_path: "Patch".to_owned(),
                    status: DiffFileStatus::Modified,
                    meta_lines: Vec::new(),
                    hunks: Vec::new(),
                    added: 0,
                    removed: 0,
                });
            }
            cur_old = hdr.old_start;
            cur_new = hdr.new_start;
            rem_old = hdr.old_count;
            rem_new = hdr.new_count;
            parsed.max_line_cols = parsed.max_line_cols.max(line.chars().count());
            cur_hunk = Some(DiffHunk {
                header: hdr.spec,
                section_heading: hdr.section,
                lines: Vec::new(),
            });
            continue;
        }

        // Inside an active hunk whose expected lines are not yet exhausted
        if cur_hunk.is_some() && (rem_old > 0 || rem_new > 0) {
            if let Some(rest) = line.strip_prefix('+') {
                let new_no = cur_new.max(1);
                cur_new = new_no.saturating_add(1);
                rem_new = rem_new.saturating_sub(1);
                parsed.max_new_line = parsed.max_new_line.max(new_no);
                parsed.max_line_cols = parsed.max_line_cols.max(display_cols(rest));
                if let Some(h) = cur_hunk.as_mut() {
                    h.lines.push(DiffLine {
                        kind: DiffLineKind::Added,
                        old_line: None,
                        new_line: Some(new_no),
                        text: rest.to_owned(),
                    });
                }
                if let Some(f) = cur_file.as_mut() {
                    f.added = f.added.saturating_add(1);
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix('-') {
                let old_no = cur_old.max(1);
                cur_old = old_no.saturating_add(1);
                rem_old = rem_old.saturating_sub(1);
                parsed.max_old_line = parsed.max_old_line.max(old_no);
                parsed.max_line_cols = parsed.max_line_cols.max(display_cols(rest));
                if let Some(h) = cur_hunk.as_mut() {
                    h.lines.push(DiffLine {
                        kind: DiffLineKind::Removed,
                        old_line: Some(old_no),
                        new_line: None,
                        text: rest.to_owned(),
                    });
                }
                if let Some(f) = cur_file.as_mut() {
                    f.removed = f.removed.saturating_add(1);
                }
                continue;
            }
            if line.starts_with("\\ ") {
                parsed.max_line_cols = parsed.max_line_cols.max(display_cols(line));
                if let Some(h) = cur_hunk.as_mut() {
                    h.lines.push(DiffLine {
                        kind: DiffLineKind::Meta,
                        old_line: None,
                        new_line: None,
                        text: line.to_owned(),
                    });
                }
                continue;
            }
            if let Some(rest) = line.strip_prefix(' ') {
                let old_no = cur_old.max(1);
                let new_no = cur_new.max(1);
                cur_old = old_no.saturating_add(1);
                cur_new = new_no.saturating_add(1);
                rem_old = rem_old.saturating_sub(1);
                rem_new = rem_new.saturating_sub(1);
                parsed.max_old_line = parsed.max_old_line.max(old_no);
                parsed.max_new_line = parsed.max_new_line.max(new_no);
                parsed.max_line_cols = parsed.max_line_cols.max(display_cols(rest));
                if let Some(h) = cur_hunk.as_mut() {
                    h.lines.push(DiffLine {
                        kind: DiffLineKind::Context,
                        old_line: Some(old_no),
                        new_line: Some(new_no),
                        text: rest.to_owned(),
                    });
                }
                continue;
            }
            if line.is_empty() {
                let old_no = cur_old.max(1);
                let new_no = cur_new.max(1);
                cur_old = old_no.saturating_add(1);
                cur_new = new_no.saturating_add(1);
                rem_old = rem_old.saturating_sub(1);
                rem_new = rem_new.saturating_sub(1);
                parsed.max_old_line = parsed.max_old_line.max(old_no);
                parsed.max_new_line = parsed.max_new_line.max(new_no);
                if let Some(h) = cur_hunk.as_mut() {
                    h.lines.push(DiffLine {
                        kind: DiffLineKind::Context,
                        old_line: Some(old_no),
                        new_line: Some(new_no),
                        text: String::new(),
                    });
                }
                continue;
            }
        }

        // Trailing "\ No newline at end of file" immediately after a finished hunk
        if cur_hunk.is_some() && line.starts_with("\\ ") {
            if let Some(h) = cur_hunk.as_mut() {
                h.lines.push(DiffLine {
                    kind: DiffLineKind::Meta,
                    old_line: None,
                    new_line: None,
                    text: line.to_owned(),
                });
            }
            continue;
        }

        // Standalone unified diff file headers (`--- path` / `+++ path`)
        if let Some(old_raw) = line.strip_prefix("--- ") {
            let old_p = extract_header_path(old_raw);
            let starts_new_file = cur_file
                .as_ref()
                .is_none_or(|f| !f.hunks.is_empty() || cur_hunk.is_some());
            if starts_new_file {
                flush_file(&mut parsed, &mut cur_file, &mut cur_hunk);
                cur_file = Some(DiffFile {
                    old_path: old_p.clone(),
                    new_path: String::new(),
                    display_path: strip_ab_prefix(&old_p).to_owned(),
                    status: if old_p == "/dev/null" {
                        DiffFileStatus::Added
                    } else {
                        DiffFileStatus::Modified
                    },
                    meta_lines: Vec::new(),
                    hunks: Vec::new(),
                    added: 0,
                    removed: 0,
                });
            } else if let Some(f) = cur_file.as_mut() {
                f.old_path = old_p.clone();
                if old_p == "/dev/null" {
                    f.status = DiffFileStatus::Added;
                }
            }
            continue;
        }

        if let Some(new_raw) = line.strip_prefix("+++ ") {
            let new_p = extract_header_path(new_raw);
            if let Some(f) = cur_file.as_mut() {
                f.new_path = new_p.clone();
                if new_p == "/dev/null" {
                    f.status = DiffFileStatus::Deleted;
                }
                f.display_path = choose_display_path(&f.old_path, &f.new_path);
            }
            continue;
        }

        // Git extended file metadata lines
        if let Some(f) = cur_file.as_mut().filter(|_| cur_hunk.is_none()) {
            if line.starts_with("new file mode ") {
                f.status = DiffFileStatus::Added;
                f.meta_lines.push(line.to_owned());
                continue;
            }
            if line.starts_with("deleted file mode ") {
                f.status = DiffFileStatus::Deleted;
                f.meta_lines.push(line.to_owned());
                continue;
            }
            if let Some(from) = line.strip_prefix("rename from ") {
                f.status = DiffFileStatus::Renamed;
                f.old_path = from.trim().to_owned();
                f.meta_lines.push(line.to_owned());
                continue;
            }
            if let Some(to) = line.strip_prefix("rename to ") {
                f.status = DiffFileStatus::Renamed;
                f.new_path = to.trim().to_owned();
                f.display_path = format!("{} → {}", strip_ab_prefix(&f.old_path), to.trim());
                f.meta_lines.push(line.to_owned());
                continue;
            }
            if line.starts_with("Binary files ") || line == "GIT binary patch" {
                f.status = DiffFileStatus::Binary;
                f.meta_lines.push(line.to_owned());
                continue;
            }
            if line.starts_with("index ")
                || line.starts_with("old mode ")
                || line.starts_with("new mode ")
                || line.starts_with("similarity index ")
                || line.starts_with("dissimilarity index ")
                || line.starts_with("copy from ")
                || line.starts_with("copy to ")
            {
                f.meta_lines.push(line.to_owned());
                continue;
            }
        }

        // Any header/commit message before the first file (e.g. git format-patch)
        if cur_file.is_none() && parsed.files.is_empty() {
            parsed.preamble.push(line.to_owned());
            parsed.max_line_cols = parsed.max_line_cols.max(display_cols(line));
        }
    }

    flush_file(&mut parsed, &mut cur_file, &mut cur_hunk);
    parsed
}

struct ParsedHunkHeader {
    spec: String,
    section: String,
    old_start: usize,
    old_count: usize,
    new_start: usize,
    new_count: usize,
}

fn parse_hunk_header(line: &str) -> Option<ParsedHunkHeader> {
    let rest = line.strip_prefix("@@ ")?;
    let end_idx = rest.find(" @@")?;
    let range_spec = &rest[..end_idx];
    let mut parts = range_spec.split_whitespace();
    let old_part = parts.next()?.strip_prefix('-')?;
    let new_part = parts.next()?.strip_prefix('+')?;
    let (old_start, old_count) = parse_hunk_range(old_part)?;
    let (new_start, new_count) = parse_hunk_range(new_part)?;
    let section = rest[(end_idx + 3)..].trim().to_owned();
    let spec = format!("@@ {range_spec} @@");
    Some(ParsedHunkHeader {
        spec,
        section,
        old_start,
        old_count,
        new_start,
        new_count,
    })
}

fn parse_hunk_range(spec: &str) -> Option<(usize, usize)> {
    if let Some((start_s, count_s)) = spec.split_once(',') {
        Some((start_s.parse().ok()?, count_s.parse().ok()?))
    } else {
        Some((spec.parse().ok()?, 1))
    }
}

fn parse_git_diff_paths(rest: &str) -> (String, String) {
    let trimmed = rest.trim();
    if let Some(pos) = trimmed.find(" b/") {
        let a = trimmed[..pos].trim().trim_matches('"');
        let b = trimmed[(pos + 1)..].trim().trim_matches('"');
        return (a.to_owned(), b.to_owned());
    }
    let mut parts = trimmed.split_whitespace();
    let a = parts.next().unwrap_or("").trim_matches('"').to_owned();
    let b = parts.next().unwrap_or("").trim_matches('"').to_owned();
    (a, b)
}

fn extract_header_path(raw: &str) -> String {
    let before_tab = raw.split('\t').next().unwrap_or(raw).trim();
    before_tab.trim_matches('"').to_owned()
}

fn strip_ab_prefix(path: &str) -> &str {
    path.strip_prefix("a/")
        .or_else(|| path.strip_prefix("b/"))
        .unwrap_or(path)
}

fn choose_display_path(old_path: &str, new_path: &str) -> String {
    let old_clean = strip_ab_prefix(old_path);
    let new_clean = strip_ab_prefix(new_path);
    if !new_clean.is_empty() && new_clean != "/dev/null" {
        if !old_clean.is_empty() && old_clean != "/dev/null" && old_clean != new_clean {
            format!("{old_clean} → {new_clean}")
        } else {
            new_clean.to_owned()
        }
    } else if !old_clean.is_empty() && old_clean != "/dev/null" {
        old_clean.to_owned()
    } else {
        "Patch".to_owned()
    }
}

fn finalize_file(file: &mut DiffFile) {
    if file.display_path.is_empty() || file.display_path == "/dev/null" {
        file.display_path = choose_display_path(&file.old_path, &file.new_path);
    }
}

pub(super) fn display_cols(line: &str) -> usize {
    let mut cols = 0_usize;
    for ch in line.chars().take(MAX_DISPLAY_LINE_BYTES) {
        cols += if ch == '\t' { 4 } else { 1 };
    }
    cols
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_handles_usize_max_hunk_line_numbers_without_overflow() {
        let max = usize::MAX;
        let diff = format!(
            "--- a/test.txt\n+++ b/test.txt\n@@ -{max},3 +{max},3 @@\n ctx\n-old\n+new\n\n"
        );
        let parsed = parse(&diff);
        assert_eq!(parsed.files.len(), 1);
        assert_eq!(parsed.files[0].hunks.len(), 1);
        assert_eq!(parsed.max_old_line, max);
        assert_eq!(parsed.max_new_line, max);
        assert_eq!(parsed.total_added, 1);
        assert_eq!(parsed.total_removed, 1);
    }
}
