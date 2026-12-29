use crate::desktop::renderers::kicad::diff::{compute_kicad_diff, KicadDiff};
use crate::desktop::renderers::probe_path;
use ai_personas::neural::{self, store};
use eframe::egui;
use rusqlite::Connection;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::{mpsc, Arc};

// Display budgets only. The inline Preview tab or full viewer can inspect either whole revision.
const INLINE_BYTES: u64 = 1024 * 1024;
const IMAGE_DIFF_MAX_BYTES: u64 = 16 * 1024 * 1024;
const KICAD_DIFF_MAX_BYTES: u64 = 24 * 1024 * 1024;
const ALIGNMENT_CELLS: usize = 2_000_000;
const LINE_DISPLAY: usize = 360;
const COMPARE_LRU_CAP: usize = 4;

type CompareResult = Result<Arc<Comparison>, String>;
type PendingCompareRx = (u64, mpsc::Receiver<(u64, Result<Comparison, String>)>);

#[derive(Default)]
pub(super) struct ComparisonSlot {
    pub comparing: Option<(String, String)>,
    serial: u64,
    pending: Option<PendingCompareRx>,
    pub result: Option<CompareResult>,
    lru: VecDeque<((String, String), CompareResult)>,
}

impl ComparisonSlot {
    pub(super) fn matches(&self, left_ref: &str, right_ref: &str) -> bool {
        self.comparing
            .as_ref()
            .is_some_and(|(l, r)| l == left_ref && r == right_ref)
    }

    pub(super) fn poll(&mut self) -> bool {
        let Some((expected_serial, rx)) = self.pending.as_ref() else {
            return false;
        };
        let expected_serial = *expected_serial;
        let received = match rx.try_recv() {
            Ok((serial, res)) => {
                self.pending = None;
                if serial != expected_serial {
                    return false;
                }
                res
            }
            Err(mpsc::TryRecvError::Empty) => return false,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.pending = None;
                Err("The file comparison reader stopped.".into())
            }
        };
        let wrapped = received.map(Arc::new);
        if let Some(key) = self.comparing.clone() {
            self.cache_insert(key, wrapped.clone());
        }
        self.result = Some(wrapped);
        true
    }

    pub(super) fn sync(
        &mut self,
        ctx: &egui::Context,
        root: &Path,
        pair: Option<(String, String)>,
        verified_change: Option<String>,
    ) {
        if self.comparing == pair {
            return;
        }
        self.comparing = pair.clone();
        self.serial = self.serial.wrapping_add(1);
        self.pending = None;
        self.result = None;

        let Some((left_ref, right_ref)) = pair else {
            return;
        };
        if let Some(cached) = self.cache_get(&left_ref, &right_ref) {
            self.result = Some(cached);
            return;
        }
        let change = verified_change.unwrap_or_default();
        let serial = self.serial;
        let (tx, rx) = mpsc::channel();
        self.pending = Some((serial, rx));
        let root_owned = root.to_owned();
        let ctx_clone = ctx.clone();
        std::thread::spawn(move || {
            let res = super::open_readonly(&root_owned)
                .and_then(|db| read(&db, &left_ref, &right_ref, &change).map_err(|e| e.to_string()));
            let _ = tx.send((serial, res));
            ctx_clone.request_repaint();
        });
    }

    pub(super) fn retry(&mut self) {
        if let Some(key) = self.comparing.take() {
            self.lru.retain(|(k, _)| k != &key);
        }
        self.serial = self.serial.wrapping_add(1);
        self.pending = None;
        self.result = None;
    }

    fn cache_get(&mut self, left_ref: &str, right_ref: &str) -> Option<CompareResult> {
        let pos = self
            .lru
            .iter()
            .position(|((l, r), _)| l == left_ref && r == right_ref)?;
        let entry = self.lru.remove(pos)?;
        let res = entry.1.clone();
        self.lru.push_back(entry);
        Some(res)
    }

    fn cache_insert(&mut self, key: (String, String), value: CompareResult) {
        self.lru.retain(|(k, _)| k != &key);
        while self.lru.len() >= COMPARE_LRU_CAP {
            self.lru.pop_front();
        }
        self.lru.push_back((key, value));
    }
}

pub(super) struct File {
    pub reference: String,
    pub path: String,
    pub bytes: u64,
    pub format: String,
    media: String,
    digest: String,
    binary: bool,
}

pub(super) struct Comparison {
    pub before: File,
    pub after: File,
    pub content: Content,
}

pub(super) enum Content {
    Identical,
    Summary(&'static str),
    Lines {
        rows: Vec<Line>,
        added: usize,
        removed: usize,
        shortened: bool,
    },
    Region {
        before: Vec<Line>,
        after: Vec<Line>,
        before_count: usize,
        after_count: usize,
    },
    KicadDiff {
        diff: Arc<KicadDiff>,
        text_diff: Box<Option<Content>>,
    },
    ImageDiff {
        before_bytes: Option<Arc<[u8]>>,
        after_bytes: Arc<[u8]>,
        is_svg: bool,
    },
}

pub(super) struct Line {
    pub old: Option<usize>,
    pub new: Option<usize>,
    pub text: String,
    pub gap: bool,
}

impl File {
    fn load(db: &Connection, reference: &str) -> neural::Result<Self> {
        let record = store::exact(db, reference)?;
        if record.reference.kind != "asset" || record.reference.handle() != reference {
            return Err(neural::failure(
                "An exact retained file revision is required.",
            ));
        }
        let path = record.body["path"].as_str().unwrap_or(reference);
        let digest = record.body["blob"]
            .as_str()
            .ok_or_else(|| neural::failure("This file has no retained byte reference."))?;
        let (media, bytes, header): (String, i64, Vec<u8>) = db.query_row(
            "SELECT media,length(bytes),substr(bytes,1,1024) FROM objects WHERE digest=?",
            [digest],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        let detected = ai_personas::neural::context::image_media(&header)
            .or_else(|| ai_personas::pdf_preview::is_pdf(&header).then_some("application/pdf"));
        let media = detected.unwrap_or(&media);
        let probed = probe_path(path, (!media.is_empty()).then_some(media));
        let extension = Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_uppercase();
        let format = if probed.tag != "FILE" {
            probed.display_name.to_owned()
        } else if media == "application/octet-stream" {
            if extension.is_empty() {
                "Unspecified format".into()
            } else {
                format!("{extension} file")
            }
        } else {
            media.to_owned()
        };
        let binary = detected.is_some()
            || media.starts_with("audio/")
            || media.starts_with("video/")
            || media.starts_with("image/") && !media.ends_with("+xml")
            || matches!(
                media,
                "application/zip" | "application/pdf" | "application/wasm" | "application/gzip"
            );
        Ok(Self {
            reference: reference.into(),
            path: path.into(),
            bytes: u64::try_from(bytes)?,
            format,
            media: media.into(),
            digest: digest.into(),
            binary,
        })
    }
}

pub(super) fn read(
    db: &Connection,
    previous: &str,
    current: &str,
    verified_change: &str,
) -> neural::Result<Comparison> {
    let before = File::load(db, previous)?;
    let after = File::load(db, current)?;
    let content = match verified_change {
        "unchanged" if before.digest == after.digest => Content::Identical,
        "changed" if before.digest != after.digest => {
            if let Some(is_svg) = image_diff_kind(&after.path, &after.media) {
                if after.bytes > IMAGE_DIFF_MAX_BYTES {
                    Content::Summary("The retained image changed (exceeds the 16 MiB inline visual diff limit). Switch to Inline preview to inspect either revision directly.")
                } else {
                    let after_bytes: Arc<[u8]> = Arc::from(store::bytes(db, &after.digest)?);
                    let before_bytes: Option<Arc<[u8]>> = if image_diff_kind(&before.path, &before.media)
                        == Some(is_svg)
                        && before.bytes <= IMAGE_DIFF_MAX_BYTES
                    {
                        store::bytes(db, &before.digest).ok().map(Arc::from)
                    } else {
                        None
                    };
                    Content::ImageDiff {
                        before_bytes,
                        after_bytes,
                        is_svg,
                    }
                }
            } else if before.binary || after.binary {
                Content::Summary("The retained bytes changed. Switch to Inline preview to inspect either revision directly, or open in the full viewer.")
            } else if let Some(ext) = kicad_pair_ext(&before.path, &after.path) {
                if before.bytes.max(after.bytes) > KICAD_DIFF_MAX_BYTES {
                    Content::Summary("The retained KiCad file changed. Inline visual diff supports KiCad files up to 24 MiB each — switch to Inline preview to inspect either revision.")
                } else {
                    let old = store::bytes(db, &before.digest)?;
                    let new = store::bytes(db, &after.digest)?;
                    if old.contains(&0) || new.contains(&0) {
                        Content::Summary("The retained bytes changed. A KiCad visual comparison requires two text files — switch to Inline preview to inspect either revision.")
                    } else {
                        let prev_str = String::from_utf8_lossy(&old);
                        let curr_str = String::from_utf8_lossy(&new);
                        let text_diff = if before.bytes.max(after.bytes) <= INLINE_BYTES {
                            match (plain_text(&old), plain_text(&new)) {
                                (Some(a), Some(b)) => Some(compare_text(a, b)),
                                _ => None,
                            }
                        } else {
                            None
                        };
                        match compute_kicad_diff(ext, &prev_str, &curr_str) {
                            Ok(diff) => Content::KicadDiff {
                                diff: Arc::new(diff),
                                text_diff: Box::new(text_diff),
                            },
                            Err(_) => text_diff.unwrap_or(Content::Summary(
                                "The retained KiCad bytes changed, but the files could not be parsed for visual diff — switch to Inline preview to inspect either revision.",
                            )),
                        }
                    }
                }
            } else if before.bytes.max(after.bytes) > INLINE_BYTES {
                Content::Summary("The retained bytes changed. Inline line diff supports text files up to 1 MiB each — switch to Inline preview to inspect either revision.")
            } else {
                let old = store::bytes(db, &before.digest)?;
                let new = store::bytes(db, &after.digest)?;
                match (plain_text(&old), plain_text(&new)) {
                    (Some(a), Some(b)) => compare_text(a, b),
                    _ => Content::Summary("The retained bytes changed. A line comparison requires two UTF-8 text files — switch to Inline preview to inspect either revision."),
                }
            }
        }
        _ => {
            return Err(neural::failure(
                "The byte evidence for these two revisions could not be verified.",
            ))
        }
    };
    Ok(Comparison {
        before,
        after,
        content,
    })
}

fn image_diff_kind(path: &str, media: &str) -> Option<bool> {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let mime = media
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if ext == "svg" || mime == "image/svg+xml" {
        return Some(true);
    }
    if matches!(
        ext.as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "tif" | "tiff"
    ) || matches!(
        mime.as_str(),
        "image/png"
            | "image/jpeg"
            | "image/gif"
            | "image/webp"
            | "image/bmp"
            | "image/x-icon"
            | "image/vnd.microsoft.icon"
            | "image/tiff"
    ) {
        return Some(false);
    }
    None
}

fn kicad_ext(path: &str) -> Option<&'static str> {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())?
        .to_ascii_lowercase();
    match ext.as_str() {
        "kicad_sch" => Some("kicad_sch"),
        "kicad_pcb" => Some("kicad_pcb"),
        "kicad_mod" => Some("kicad_mod"),
        "kicad_sym" => Some("kicad_sym"),
        _ => None,
    }
}

fn kicad_pair_ext(before_path: &str, after_path: &str) -> Option<&'static str> {
    match (kicad_ext(before_path), kicad_ext(after_path)) {
        (Some(a), Some(b)) if a == b => Some(a),
        (None, Some(ext)) | (Some(ext), None) => Some(ext),
        _ => None,
    }
}

fn plain_text(bytes: &[u8]) -> Option<&str> {
    let text = std::str::from_utf8(bytes).ok()?;
    (!text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')))
    .then_some(text)
}

fn display_line(line: &str) -> (String, bool) {
    let (line, ending) = if let Some(s) = line.strip_suffix("\r\n") {
        (s, "  [CRLF]")
    } else if let Some(s) = line.strip_suffix('\n') {
        (s, "")
    } else {
        (line, "  [no final newline]")
    };
    let mut chars = line.chars();
    let mut text: String = chars.by_ref().take(LINE_DISPLAY).collect();
    let shortened = chars.next().is_some();
    if shortened {
        text.push('…');
    }
    text.push_str(ending);
    (text, shortened)
}

fn compare_text(old: &str, new: &str) -> Content {
    // Including the terminator makes a changed line ending or final newline visible.
    let a: Vec<_> = old.split_inclusive('\n').collect();
    let b: Vec<_> = new.split_inclusive('\n').collect();
    let prefix = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (x, y) = (&a[prefix..a.len() - suffix], &b[prefix..b.len() - suffix]);
    if x.len().saturating_add(y.len()) > 18_000
        || (x.len() + 1).saturating_mul(y.len() + 1) > ALIGNMENT_CELLS
    {
        // The outer common lines are proven. Show the remaining region as
        // source excerpts without describing every line in it as an edit.
        let side = |lines: &[&str], old: bool| {
            lines
                .iter()
                .take(12)
                .enumerate()
                .map(|(i, text)| Line {
                    old: old.then_some(prefix + i + 1),
                    new: (!old).then_some(prefix + i + 1),
                    text: display_line(text).0,
                    gap: false,
                })
                .collect()
        };
        return Content::Region {
            before: side(x, true),
            after: side(y, false),
            before_count: x.len(),
            after_count: y.len(),
        };
    }
    // A complete longest common subsequence of the differing region gives
    // true insert/delete counts. The matrix is bounded before allocation.
    let stride = y.len() + 1;
    let mut lengths = vec![0_u32; (x.len() + 1) * stride];
    for i in (0..x.len()).rev() {
        for j in (0..y.len()).rev() {
            lengths[i * stride + j] = if x[i] == y[j] {
                lengths[(i + 1) * stride + j + 1] + 1
            } else {
                lengths[(i + 1) * stride + j].max(lengths[i * stride + j + 1])
            };
        }
    }
    let mut indices = Vec::new();
    for i in prefix.saturating_sub(1)..prefix {
        indices.push((Some(i), Some(i)));
    }
    let (mut i, mut j, mut added, mut removed) = (0, 0, 0, 0);
    while i < x.len() || j < y.len() {
        if i < x.len() && j < y.len() && x[i] == y[j] {
            indices.push((Some(prefix + i), Some(prefix + j)));
            i += 1;
            j += 1;
        } else if i < x.len()
            && (j == y.len() || lengths[(i + 1) * stride + j] >= lengths[i * stride + j + 1])
        {
            indices.push((Some(prefix + i), None));
            i += 1;
            removed += 1;
        } else {
            indices.push((None, Some(prefix + j)));
            j += 1;
            added += 1;
        }
    }
    if suffix > 0 {
        indices.push((Some(a.len() - suffix), Some(b.len() - suffix)));
    }
    let mut rows = Vec::new();
    let mut shortened = false;
    let mut gap = false;
    for (i, &(old, new)) in indices.iter().enumerate() {
        if old.is_some()
            && new.is_some()
            && !indices[i.saturating_sub(1)..(i + 2).min(indices.len())]
                .iter()
                .any(|(x, y)| x.is_none() || y.is_none())
        {
            gap = true;
            continue;
        }
        let text = old.map(|n| a[n]).unwrap_or_else(|| b[new.unwrap()]);
        let (text, clipped) = display_line(text);
        shortened |= clipped;
        rows.push(Line {
            old: old.map(|n| n + 1),
            new: new.map(|n| n + 1),
            text,
            gap,
        });
        gap = false;
    }
    Content::Lines {
        rows,
        added,
        removed,
        shortened,
    }
}
