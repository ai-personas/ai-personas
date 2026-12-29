//! Async artifact Quick-Peek loader, bounded worker cap, and crisp tonal shelf
//! preview renderer for the right Focus drawer.
use super::{
    delta_pill_button, drawer_file_markdown, find_revision_for_artifact, micro_source_tag,
    non_empty, State, CORAL, TEAL,
};
use super::super::{canvas::StageDeltaView, model::DeliveryArtifact, View};
use super::super::super::{data, widgets::palette_is_dark};
use crate::desktop::{
    delta::{
        service::{DeltaService, Priority},
        ui::{paint_delta_inspector, paint_delta_mini_thumb, DeltaInspectorState, InspectMode},
        DefaultInspectMode, DeltaResult, DeltaVisual, FileRevisionLedger,
    },
    design, document,
    fmt::format_bytes,
    theme,
};
use eframe::egui::{self, pos2, vec2, Color32, RichText, Stroke, Ui};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::mpsc,
};

const QUICK_PEEK_CACHE_CAP: usize = 16;
const MAX_IN_FLIGHT_QUICK_PEEKS: usize = 3;
const QUICK_PEEK_MAX_BYTES: usize = 12_288;
const QUICK_PEEK_MD_MAX_BYTES: usize = 24_576;
const QUICK_PEEK_MAX_LINES: usize = 18;
const QUICK_PEEK_MAX_CHARS: usize = 1100;
const QUICK_PEEK_MD_MAX_LINES: usize = 48;
const QUICK_PEEK_MD_MAX_CHARS: usize = 4_000;

enum QuickPeekBody {
    Markdown(String),
    Code { text: String, lang: String },
    Text(String),
    Binary { summary: String },
    Error(String),
}

struct QuickPeekLoaded {
    body: QuickPeekBody,
    truncated: bool,
    total_bytes: Option<u64>,
}

pub(super) struct QuickPeekEntry {
    loaded: Option<QuickPeekLoaded>,
    rx: Option<mpsc::Receiver<QuickPeekLoaded>>,
    last_used: u64,
}

fn truncate_snippet(text: &str) -> (String, bool) {
    let mut out = String::new();
    let mut chars = 0usize;
    let mut truncated = false;
    for (lines, raw_line) in text.lines().enumerate() {
        if lines >= QUICK_PEEK_MAX_LINES {
            truncated = true;
            break;
        }
        if lines > 0 {
            out.push('\n');
            chars += 1;
        }
        let line_chars = raw_line.chars().count();
        if chars + line_chars > QUICK_PEEK_MAX_CHARS {
            let room = QUICK_PEEK_MAX_CHARS.saturating_sub(chars);
            let cut: String = raw_line.chars().take(room).collect();
            out.push_str(cut.trim_end());
            truncated = true;
            break;
        }
        out.push_str(raw_line);
        chars += line_chars;
    }
    (out, truncated)
}

fn decode_peek_text(bytes: &[u8]) -> Option<String> {
    if let Some((rest, le)) = bytes
        .strip_prefix(&[0xff, 0xfe])
        .map(|s| (s, true))
        .or_else(|| bytes.strip_prefix(&[0xfe, 0xff]).map(|s| (s, false)))
    {
        let even = rest.len() - (rest.len() % 2);
        let units: Vec<u16> = rest[..even]
            .chunks_exact(2)
            .map(|c| {
                if le {
                    u16::from_le_bytes([c[0], c[1]])
                } else {
                    u16::from_be_bytes([c[0], c[1]])
                }
            })
            .collect();
        return Some(String::from_utf16_lossy(&units));
    }
    let body = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
    if body
        .iter()
        .take(4096)
        .any(|b| matches!(b, 0..=7 | 14..=26 | 28..=31 | 127))
    {
        return None;
    }
    match std::str::from_utf8(body) {
        Ok(s) => Some(s.to_owned()),
        Err(_) => Some(String::from_utf8_lossy(body).into_owned()),
    }
}

fn truncate_markdown_snippet(text: &str) -> (String, bool) {
    let mut out = String::new();
    let mut chars = 0usize;
    let mut truncated = false;
    let mut open_fence: Option<char> = None;

    for (lines, raw_line) in text.lines().enumerate() {
        if lines >= QUICK_PEEK_MD_MAX_LINES {
            truncated = true;
            break;
        }
        let trimmed = raw_line.trim_start();
        if let Some(fence_ch) = open_fence {
            if trimmed.starts_with(fence_ch) && trimmed.chars().take_while(|&c| c == fence_ch).count() >= 3 {
                open_fence = None;
            }
        } else if trimmed.starts_with("```") {
            open_fence = Some('`');
        } else if trimmed.starts_with("~~~") {
            open_fence = Some('~');
        }

        if lines > 0 {
            out.push('\n');
            chars += 1;
        }
        let line_chars = raw_line.chars().count();
        if chars + line_chars > QUICK_PEEK_MD_MAX_CHARS {
            let room = QUICK_PEEK_MD_MAX_CHARS.saturating_sub(chars);
            let cut: String = raw_line.chars().take(room).collect();
            out.push_str(cut.trim_end());
            truncated = true;
            break;
        }
        out.push_str(raw_line);
        chars += line_chars;
    }

    if truncated {
        if let Some(fence_ch) = open_fence {
            out.push('\n');
            for _ in 0..3 {
                out.push(fence_ch);
            }
        }
    }
    (out, truncated)
}

fn artifact_base_dir(root: &Path, artifact: &DeliveryArtifact) -> Option<PathBuf> {
    let raw = artifact.path.trim();
    if !raw.is_empty() {
        let joined = root.join(raw);
        if let Some(parent) = joined.parent() {
            return Some(parent.to_path_buf());
        }
    }
    Some(root.to_path_buf())
}

fn peek_code_lang(ext: &str, media: &str) -> Option<&'static str> {
    if ext == "json" || media.contains("json") {
        return Some("json");
    }
    match ext {
        "rs" => Some("rust"),
        "py" => Some("python"),
        "ts" => Some("ts"),
        "tsx" => Some("tsx"),
        "js" | "mjs" | "cjs" => Some("js"),
        "jsx" => Some("jsx"),
        "toml" => Some("toml"),
        "yaml" | "yml" => Some("yaml"),
        "sh" | "bash" | "zsh" => Some("bash"),
        "sql" => Some("sql"),
        "html" | "htm" => Some("html"),
        "css" => Some("css"),
        "scss" => Some("scss"),
        "c" | "h" => Some("c"),
        "cpp" | "cc" | "cxx" | "hpp" => Some("cpp"),
        "go" => Some("go"),
        "java" => Some("java"),
        "xml" => Some("xml"),
        "svg" => Some("svg"),
        "diff" | "patch" => Some("diff"),
        "mmd" | "mermaid" => Some("mermaid"),
        "dot" | "gv" => Some("dot"),
        "tex" => Some("tex"),
        "typ" => Some("typ"),
        "rst" => Some("rst"),
        "csv" => Some("csv"),
        _ => None,
    }
}

fn is_non_text_peek_ext(ext: &str, media: &str) -> bool {
    matches!(
        ext,
        "pdf"
            | "svg"
            | "png"
            | "jpg"
            | "jpeg"
            | "gif"
            | "webp"
            | "bmp"
            | "ico"
            | "tif"
            | "tiff"
            | "zip"
            | "tar"
            | "gz"
            | "tgz"
            | "bz2"
            | "xz"
            | "7z"
            | "rar"
            | "whl"
            | "jar"
            | "epub"
            | "stl"
            | "3mf"
            | "glb"
            | "sqlite"
            | "sqlite3"
            | "db"
            | "docx"
            | "xlsx"
            | "pptx"
            | "odt"
            | "ods"
            | "odp"
            | "wav"
            | "mp3"
            | "ogg"
            | "flac"
            | "mp4"
            | "webm"
            | "mov"
            | "bin"
            | "wasm"
            | "kicad_sch"
            | "kicad_pcb"
            | "kicad_mod"
            | "kicad_sym"
    ) || media.starts_with("image/")
        || media.starts_with("audio/")
        || media.starts_with("video/")
        || media == "application/pdf"
        || media == "application/zip"
}

fn binary_quick_peek_summary(
    path: &str,
    media: &str,
    revision: Option<u64>,
    total_bytes: Option<u64>,
) -> QuickPeekLoaded {
    let fmt = crate::desktop::renderers::probe_path(path, (!media.is_empty()).then_some(media));
    let mut parts = vec![format!("Format: {} ({})", fmt.display_name, fmt.tag)];
    if !media.is_empty() {
        parts.push(format!("Media: {media}"));
    }
    if let Some(sz) = total_bytes {
        parts.push(format!("Size: {}", format_bytes(sz)));
    }
    if let Some(rev) = revision {
        parts.push(format!("Revision: v{rev}"));
    }
    QuickPeekLoaded {
        body: QuickPeekBody::Binary {
            summary: parts.join("  ·  "),
        },
        truncated: false,
        total_bytes,
    }
}

/// Pre-check non-text binary extensions / media types BEFORE opening SQLite or
/// reading blob bytes from CAS/disk so large binaries never spike RAM or spawn I/O.
fn quick_peek_binary_preflight(
    path: &str,
    media: &str,
    revision: Option<u64>,
    known_size: Option<u64>,
) -> Option<QuickPeekLoaded> {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if is_non_text_peek_ext(&ext, media) {
        Some(binary_quick_peek_summary(path, media, revision, known_size))
    } else {
        None
    }
}

fn load_quick_peek(
    root: &Path,
    reference: &str,
    path: &str,
    media: &str,
    revision: Option<u64>,
    known_size: Option<u64>,
) -> QuickPeekLoaded {
    if let Some(binary) = quick_peek_binary_preflight(path, media, revision, known_size) {
        return binary;
    }

    let load_raw = || -> Result<(Vec<u8>, String), String> {
        let db = data::open(root).map_err(|e| e.to_string())?;
        if let Some(digest) = reference.strip_prefix("object:") {
            let (bytes, _) = data::preview_bytes(&db, digest).map_err(|e| e.to_string())?;
            return Ok((bytes, media.to_owned()));
        }
        let record =
            ai_personas::neural::store::exact(&db, reference).map_err(|e| e.to_string())?;
        if record.reference.kind == "asset" {
            let digest = record.body["blob"]
                .as_str()
                .ok_or_else(|| "Artifact has no retained bytes.".to_owned())?;
            let (bytes, _) = data::preview_bytes(&db, digest).map_err(|e| e.to_string())?;
            return Ok((bytes, media.to_owned()));
        }
        let bytes = ai_personas::neural::store::bytes(&db, &record.reference.digest)
            .map_err(|e| e.to_string())?;
        Ok((bytes, "application/json".to_owned()))
    };

    let (bytes, resolved_media) = match load_raw() {
        Ok(pair) => pair,
        Err(err) => {
            return QuickPeekLoaded {
                body: QuickPeekBody::Error(err),
                truncated: false,
                total_bytes: known_size,
            };
        }
    };
    let total_bytes = Some(bytes.len() as u64).or(known_size);
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();

    let is_markdown = matches!(ext.as_str(), "md" | "markdown" | "mdown" | "mkd" | "mdx")
        || resolved_media.contains("markdown");
    let byte_cap = if is_markdown {
        QUICK_PEEK_MD_MAX_BYTES
    } else {
        QUICK_PEEK_MAX_BYTES
    };
    let capped_len = bytes.len().min(byte_cap);
    let byte_capped = bytes.len() > capped_len;
    let skip_text = is_non_text_peek_ext(&ext, &resolved_media);

    if !skip_text {
        if let Some(decoded) = decode_peek_text(&bytes[..capped_len]) {
            if is_markdown {
                let (snippet, line_cut) = truncate_markdown_snippet(&decoded);
                return QuickPeekLoaded {
                    body: QuickPeekBody::Markdown(snippet),
                    truncated: byte_capped || line_cut,
                    total_bytes,
                };
            }
            if let Some(lang) = peek_code_lang(&ext, &resolved_media) {
                let formatted = if lang == "json" && !byte_capped {
                    serde_json::from_str::<serde_json::Value>(&decoded)
                        .ok()
                        .and_then(|v| serde_json::to_string_pretty(&v).ok())
                        .unwrap_or(decoded)
                } else {
                    decoded
                };
                let (snippet, line_cut) = truncate_snippet(&formatted);
                return QuickPeekLoaded {
                    body: QuickPeekBody::Code {
                        text: snippet,
                        lang: lang.to_owned(),
                    },
                    truncated: byte_capped || line_cut,
                    total_bytes,
                };
            }
            let (snippet, line_cut) = truncate_snippet(&decoded);
            return QuickPeekLoaded {
                body: QuickPeekBody::Text(snippet),
                truncated: byte_capped || line_cut,
                total_bytes,
            };
        }
    }

    binary_quick_peek_summary(path, &resolved_media, revision, total_bytes)
}

fn ensure_quick_peek<'a>(
    ctx: &egui::Context,
    cache: &'a mut BTreeMap<String, QuickPeekEntry>,
    lru_clock: &mut u64,
    root: &Path,
    artifact: &DeliveryArtifact,
) -> Option<&'a QuickPeekEntry> {
    // Poll all in-flight quick-peek loaders so completed entries free slots even if scrolled past.
    for (key, entry) in cache.iter_mut() {
        if let Some(rx) = &entry.rx {
            match rx.try_recv() {
                Ok(loaded) => {
                    entry.loaded = Some(loaded);
                    entry.rx = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    entry.loaded = Some(QuickPeekLoaded {
                        body: QuickPeekBody::Error("Preview loader stopped.".to_owned()),
                        truncated: false,
                        total_bytes: if key.as_str() == artifact.reference.as_str() {
                            artifact.size
                        } else {
                            None
                        },
                    });
                    entry.rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
    }
    *lru_clock = lru_clock.wrapping_add(1);
    let now_tick = *lru_clock;
    if let Some(entry) = cache.get_mut(&artifact.reference) {
        entry.last_used = now_tick;
    } else {
        let in_flight = cache.values().filter(|e| e.rx.is_some()).count();
        if in_flight >= MAX_IN_FLIGHT_QUICK_PEEKS {
            return None;
        }
        if cache.len() >= QUICK_PEEK_CACHE_CAP {
            if let Some(evict_key) = cache
                .iter()
                .filter(|(k, v)| k.as_str() != artifact.reference.as_str() && v.rx.is_none())
                .min_by_key(|(_, v)| v.last_used)
                .map(|(k, _)| k.clone())
            {
                cache.remove(&evict_key);
            }
        }
        if let Some(binary) = quick_peek_binary_preflight(
            &artifact.path,
            &artifact.media,
            artifact.revision,
            artifact.size,
        ) {
            cache.insert(
                artifact.reference.clone(),
                QuickPeekEntry {
                    loaded: Some(binary),
                    rx: None,
                    last_used: now_tick,
                },
            );
        } else {
            let (tx, rx) = mpsc::channel();
            let root = root.to_path_buf();
            let reference = artifact.reference.clone();
            let path = artifact.path.clone();
            let media = artifact.media.clone();
            let revision = artifact.revision;
            let size = artifact.size;
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let loaded = load_quick_peek(&root, &reference, &path, &media, revision, size);
                let _ = tx.send(loaded);
                ctx.request_repaint();
            });
            cache.insert(
                artifact.reference.clone(),
                QuickPeekEntry {
                    loaded: None,
                    rx: Some(rx),
                    last_used: now_tick,
                },
            );
        }
    }
    cache.get(&artifact.reference)
}

fn delta_has_diff_view_local(res: &DeltaResult) -> bool {
    match &res.visual {
        DeltaVisual::Document(_)
        | DeltaVisual::Metrics(_)
        | DeltaVisual::Kicad(_)
        | DeltaVisual::Code(_)
        | DeltaVisual::Archive(_) => true,
        DeltaVisual::Image(img) => {
            img.before_rgba
                .as_deref()
                .is_some_and(|c| c.size[0] > 0 && c.size[1] > 0 && !c.pixels.is_empty())
                && img.after_rgba.size[0] > 0
                && img.after_rgba.size[1] > 0
                && !img.after_rgba.pixels.is_empty()
        }
        DeltaVisual::RichPreview(r) => {
            r.secondary_hunks.is_some() || r.secondary_archive.is_some()
        }
        DeltaVisual::SummaryOnly { .. } => false,
    }
}

fn has_headerless_toggle_row(delta: Option<&DeltaResult>) -> bool {
    let preview_payload = delta.and_then(|res| DeltaVisual::preview(&res.visual));
    let has_diff_view = delta.is_some_and(delta_has_diff_view_local);
    let can_toggle_mode = preview_payload.is_some() && has_diff_view;
    let has_before_preview = preview_payload.is_some_and(|pl| pl.before.is_some());
    can_toggle_mode || has_before_preview
}

fn headerless_toggles_active(
    delta: Option<&DeltaResult>,
    inspector: &DeltaInspectorState,
) -> (bool, bool) {
    let preview_payload = delta.and_then(|res| DeltaVisual::preview(&res.visual));
    let has_diff_view = delta.is_some_and(delta_has_diff_view_local);
    let can_toggle_mode = preview_payload.is_some() && has_diff_view;
    let active_mode = match preview_payload {
        Some(payload) if can_toggle_mode => inspector.inspect_mode.unwrap_or(
            match payload.default_mode {
                DefaultInspectMode::PreviewFirst => InspectMode::Preview,
                DefaultInspectMode::DiffFirst => InspectMode::Diff,
            },
        ),
        Some(_) => InspectMode::Preview,
        None => InspectMode::Diff,
    };
    let has_before_preview = preview_payload.is_some_and(|pl| pl.before.is_some());
    let show_side_now = active_mode == InspectMode::Preview && has_before_preview;
    (can_toggle_mode, show_side_now)
}

fn measure_segmented_toggle_w(ui: &Ui, first: &str, second: &str, compact: bool) -> f32 {
    let font_sz = 10.0_f32;
    let pad_x = if compact { 5.0_f32 } else { 6.5_f32 };
    let seg_w = |label: &str| {
        let bold_w = egui::WidgetText::from(design::mono_bold(label, font_sz))
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::TextStyle::Button,
            )
            .size()
            .x;
        let reg_w = egui::WidgetText::from(RichText::new(label).monospace().size(font_sz))
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Extend),
                f32::INFINITY,
                egui::TextStyle::Button,
            )
            .size()
            .x;
        (bold_w.max(reg_w) + pad_x * 2.0_f32).ceil()
    };
    3.0_f32 + seg_w(first) + seg_w(second)
}

fn measure_micro_tag_w(ui: &Ui, label: &str) -> f32 {
    let g = egui::WidgetText::from(design::mono_bold(label, 10.0_f32)).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    (g.size().x + 7.0_f32).ceil()
}

fn quick_peek_inspector_height(delta: Option<&DeltaResult>) -> f32 {
    match delta.map(|d| &d.visual) {
        Some(DeltaVisual::Document(d)) => {
            // Reclaiming the redundant top shelf bar gives the preview viewport ~28px more height.
            let has_sections = !d.section_markers.is_empty()
                || !d.added_sections.is_empty()
                || !d.modified_sections.is_empty()
                || !d.removed_sections.is_empty();
            if has_sections {
                264.0_f32
            } else {
                244.0_f32
            }
        }
        Some(DeltaVisual::RichPreview(r)) => {
            let has_toggles = r.secondary_hunks.is_some()
                || r.secondary_archive.is_some()
                || r.preview.before.is_some();
            if has_toggles {
                244.0_f32
            } else {
                208.0_f32
            }
        }
        Some(DeltaVisual::Image(img)) => {
            if img.preview.is_some() {
                244.0_f32
            } else {
                208.0_f32
            }
        }
        Some(DeltaVisual::Metrics(m)) => {
            if m.preview.is_some() {
                244.0_f32
            } else {
                let rows_h = (m.rows.len().clamp(1, 3) as f32) * 75.0_f32;
                rows_h.clamp(160.0_f32, 224.0_f32)
            }
        }
        Some(DeltaVisual::Code(c)) => {
            let overhead = (if !c.changed_symbols.is_empty() {
                27.0_f32
            } else {
                0.0_f32
            }) + (if c.truncated { 20.0_f32 } else { 0.0_f32 })
                + 8.0_f32;
            (overhead + (c.hunks.len().max(1) as f32) * 17.0_f32).clamp(160.0_f32, 224.0_f32)
        }
        Some(DeltaVisual::Archive(a)) => {
            let groups = usize::from(!a.added.is_empty())
                + usize::from(!a.modified.is_empty())
                + usize::from(!a.removed.is_empty());
            let total_rows = a
                .added
                .len()
                .saturating_add(a.modified.len())
                .saturating_add(a.removed.len())
                .saturating_add(groups)
                .saturating_add(usize::from(a.unchanged > 0))
                .max(1);
            (10.0_f32 + (total_rows as f32) * 22.0_f32).clamp(160.0_f32, 224.0_f32)
        }
        Some(DeltaVisual::Kicad(_)) => 216.0_f32,
        Some(DeltaVisual::SummaryOnly { .. }) | None => 160.0_f32,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_quick_peek_card(
    ui: &mut Ui,
    view: &View,
    state: &mut State,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    delta_view: &mut StageDeltaView,
    artifact: &DeliveryArtifact,
) {
    let p = theme::palette(ui);
    let dark = palette_is_dark(p);
    let matched_rev = find_revision_for_artifact(ledger, artifact);
    let matched_delta = matched_rev
        .and_then(|rev| delta_service.get_or_request(rev.delta_key(), Priority::Interactive));
    let badge_col = Color32::from_rgb(artifact.color[0], artifact.color[1], artifact.color[2]);
    let spine_tone = if artifact.color == [0, 0, 0] {
        p.accent
    } else {
        badge_col
    };

    let path_str = non_empty(&artifact.path)
        .or_else(|| matched_rev.and_then(|r| non_empty(&r.current.path)))
        .unwrap_or(&artifact.reference);
    let delta_chips: Vec<(String, Color32)> = if let Some(rev) = matched_rev {
        if let Some(res) = matched_delta.as_deref() {
            let mut out: Vec<(String, Color32)> = res
                .chips
                .iter()
                .filter(|(txt, _)| !txt.trim().eq_ignore_ascii_case(artifact.badge.trim()))
                .take(2)
                .cloned()
                .collect();
            if out.is_empty() {
                if let Some(bd) = rev.byte_delta().filter(|&b| b != 0) {
                    let (txt, tone) = if bd > 0 {
                        (format!("+{}", format_bytes(bd as u64)), theme::GREEN)
                    } else {
                        (format!("-{}", format_bytes(bd.unsigned_abs())), CORAL)
                    };
                    out.push((txt, tone));
                }
            }
            out
        } else if let Some(bd) = rev.byte_delta().filter(|&b| b != 0) {
            let (txt, tone) = if bd > 0 {
                (format!("+{}", format_bytes(bd as u64)), theme::GREEN)
            } else {
                (format!("-{}", format_bytes(bd.unsigned_abs())), CORAL)
            };
            vec![(txt, tone)]
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };

    // Crisp hairline-framed tonal shelf with nested left spine accent
    let shelf_resp = egui::Frame::new()
        .fill(p.field)
        .stroke(Stroke::new(
            0.85_f32,
            if dark { p.hairline } else { p.border },
        ))
        .corner_radius(6)
        .inner_margin(egui::Margin {
            left: 11,
            right: 8,
            top: 6,
            bottom: 6,
        })
        .show(ui, |ui| {
            let inner_w = ui.available_width().max(120.0_f32);
            ui.set_width(inner_w);
            let narrow = inner_w < 320.0_f32;
            let compact_image = if narrow {
                matched_delta.as_deref().and_then(|d| match &d.visual {
                    DeltaVisual::Image(img) => Some(img),
                    _ => None,
                })
            } else {
                None
            };
            let merge_into_inspector_bar = compact_image.is_none()
                && matched_rev.is_some()
                && has_headerless_toggle_row(matched_delta.as_deref());

            if !merge_into_inspector_bar && !narrow {
                // Single top relative-path + `+N -M` delta badges bar (when inspector has no toggle row)
                egui::Sides::new()
                    .height(18.0_f32)
                    .spacing(6.0_f32)
                    .shrink_left()
                    .show(
                        ui,
                        |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(path_str)
                                        .monospace()
                                        .size(10.0_f32)
                                        .color(p.muted),
                                )
                                .truncate(),
                            )
                            .on_hover_ui(|ui| {
                                ui.label(format!("{path_str}\n{}", artifact.reference));
                            });
                        },
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 4.0_f32;
                            for (txt, col) in delta_chips.iter().rev() {
                                micro_source_tag(ui, txt, *col);
                            }
                        },
                    );
                ui.add_space(4.0_f32);
            }

            if let Some(rev) = matched_rev {
                if let Some(img) = compact_image {
                    let aspect =
                        (img.after_size[1].max(1) as f32) / (img.after_size[0].max(1) as f32);
                    let thumb_h = (inner_w * aspect).clamp(96.0_f32, 122.0_f32);
                    let (thumb_rect, thumb_resp) =
                        ui.allocate_exact_size(vec2(inner_w, thumb_h), egui::Sense::click());
                    paint_delta_mini_thumb(
                        ui,
                        thumb_rect,
                        rev,
                        matched_delta.as_deref(),
                        delta_service,
                        spine_tone,
                        p,
                        dark,
                    );
                    if thumb_resp.hovered() {
                        ui.painter().rect_stroke(
                            thumb_rect,
                            egui::CornerRadius::same(4),
                            Stroke::new(1.0_f32, p.border_for(spine_tone)),
                            egui::StrokeKind::Inside,
                        );
                    }
                    if thumb_resp
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_ui(|ui| {
                            ui.label(format!("{path_str}\nClick to inspect on Stage"));
                        })
                        .clicked()
                    {
                        delta_view.open_revision(rev.id, Some(rev.persona_id.clone()), true);
                    }
                } else {
                    let inspector_h = quick_peek_inspector_height(matched_delta.as_deref());
                    let (_, viewport_rect) = ui.allocate_space(vec2(inner_w, inspector_h));
                    {
                        let mut inspector_ui = ui.new_child(
                            egui::UiBuilder::new()
                                .id_salt(("drawer-quick-peek-delta", rev.id))
                                .max_rect(viewport_rect)
                                .layout(egui::Layout::top_down(egui::Align::Min)),
                        );
                        inspector_ui
                            .set_clip_rect(viewport_rect.intersect(inspector_ui.clip_rect()));
                        inspector_ui.set_width(inner_w);
                        paint_delta_inspector(
                            &mut inspector_ui,
                            rev,
                            matched_delta.as_deref(),
                            delta_service,
                            &mut state.delta_inspector,
                            inspector_h,
                            crate::desktop::delta::ui::DeltaChromeMode::Headerless,
                            p,
                            dark,
                        );
                    }

                    // Merge path + `+N −M` delta chips onto the left side of the same 22px shelf bar
                    // where Headerless paints `[After|Before]` and `[Preview|Diff]` on the right.
                    if merge_into_inspector_bar {
                        let (can_toggle_mode, show_side_now) = headerless_toggles_active(
                            matched_delta.as_deref(),
                            &state.delta_inspector,
                        );
                        let headerless_compact = inner_w < 220.0_f32;
                        let mut toggles_w = 0.0_f32;
                        if can_toggle_mode {
                            toggles_w += measure_segmented_toggle_w(
                                ui,
                                "Preview",
                                "Diff",
                                headerless_compact,
                            );
                        }
                        if show_side_now {
                            if toggles_w > 0.0_f32 {
                                toggles_w += 5.0_f32;
                            }
                            toggles_w += measure_segmented_toggle_w(
                                ui,
                                "After",
                                "Before",
                                headerless_compact,
                            );
                        }
                        let left_w = (inner_w - toggles_w - 6.0_f32).max(0.0_f32);
                        if left_w >= 26.0_f32 {
                            let left_rect = egui::Rect::from_min_size(
                                viewport_rect.min,
                                vec2(left_w, 22.0_f32),
                            );
                            let mut left_ui = ui.new_child(
                                egui::UiBuilder::new()
                                    .id_salt(("drawer-quick-peek-merged-hdr", rev.id))
                                    .max_rect(left_rect)
                                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                            );
                            left_ui.set_clip_rect(left_rect.intersect(left_ui.clip_rect()));
                            left_ui.spacing_mut().item_spacing.x = 4.0_f32;

                            let chips_w: f32 = delta_chips
                                .iter()
                                .map(|(txt, _)| measure_micro_tag_w(&left_ui, txt))
                                .sum::<f32>()
                                + (delta_chips.len().saturating_sub(1) as f32) * 4.0_f32;
                            let show_path = !narrow
                                && (delta_chips.is_empty()
                                    || left_w - chips_w - 6.0_f32 >= 42.0_f32);

                            if show_path {
                                let path_cap = if delta_chips.is_empty() {
                                    left_w
                                } else {
                                    (left_w - chips_w - 6.0_f32).max(24.0_f32)
                                };
                                left_ui.allocate_ui_with_layout(
                                    vec2(path_cap, 18.0_f32),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.set_max_width(path_cap);
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(path_str)
                                                    .monospace()
                                                    .size(10.0_f32)
                                                    .color(p.muted),
                                            )
                                            .truncate(),
                                        )
                                        .on_hover_ui(|ui| {
                                            ui.label(format!("{path_str}\n{}", artifact.reference));
                                        });
                                    },
                                );
                            }
                            let mut used_chips_w = 0.0_f32;
                            for (txt, col) in &delta_chips {
                                let tw = measure_micro_tag_w(&left_ui, txt);
                                let needed = if used_chips_w > 0.0_f32 {
                                    tw + 4.0_f32
                                } else {
                                    tw
                                };
                                if left_ui.available_width() + 0.5_f32 >= needed {
                                    micro_source_tag(&mut left_ui, txt, *col);
                                    used_chips_w += needed;
                                }
                            }
                            if !show_path {
                                let hover_resp = left_ui.interact(
                                    left_rect,
                                    left_ui.make_persistent_id(("qp-merged-tip", rev.id)),
                                    egui::Sense::hover(),
                                );
                                hover_resp.on_hover_ui(|ui| {
                                    ui.label(format!("{path_str}\n{}", artifact.reference));
                                });
                            }
                        }
                    }
                }
            } else {
                let entry = ensure_quick_peek(
                    ui.ctx(),
                    &mut state.peek_cache,
                    &mut state.peek_lru_clock,
                    view.root,
                    artifact,
                );
                match entry.and_then(|e| e.loaded.as_ref()) {
                    None => {
                        ui.horizontal(|ui| {
                            design::inline_calm_spinner(ui, 13.0_f32, p.accent);
                            ui.label(
                                RichText::new("Loading quick preview…")
                                    .size(11.5_f32)
                                    .color(p.muted),
                            );
                        });
                    }
                    Some(loaded) => {
                        match &loaded.body {
                            QuickPeekBody::Markdown(text) => {
                                let base_dir = artifact_base_dir(view.root, artifact);
                                egui::ScrollArea::vertical()
                                    .id_salt(("drawer-peek-md", &artifact.reference))
                                    .max_width(inner_w)
                                    .max_height(248.0_f32)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        drawer_file_markdown(ui, text, base_dir.as_deref());
                                    });
                            }
                            QuickPeekBody::Code { text, lang } => {
                                egui::ScrollArea::vertical()
                                    .id_salt(("drawer-peek-code", &artifact.reference))
                                    .max_width(inner_w)
                                    .max_height(224.0_f32)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        document::code(ui, text, lang);
                                    });
                            }
                            QuickPeekBody::Text(text) => {
                                egui::ScrollArea::vertical()
                                    .id_salt(("drawer-peek-txt", &artifact.reference))
                                    .max_width(inner_w)
                                    .max_height(210.0_f32)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(text)
                                                    .monospace()
                                                    .size(11.0_f32)
                                                    .color(p.text),
                                            )
                                            .wrap()
                                            .selectable(true),
                                        );
                                    });
                            }
                            QuickPeekBody::Binary { summary } => {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(summary)
                                            .monospace()
                                            .size(10.5_f32)
                                            .color(p.text),
                                    )
                                    .wrap(),
                                );
                                ui.add_space(2.0_f32);
                                ui.label(
                                    RichText::new(
                                        "Visual / binary asset — use ↗ on the file row to open full viewer.",
                                    )
                                    .size(11.5_f32)
                                    .color(p.muted),
                                );
                            }
                            QuickPeekBody::Error(err) => {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(err).size(11.5_f32).color(p.muted),
                                    )
                                    .wrap(),
                                );
                            }
                        }
                        if loaded.truncated {
                            ui.add_space(3.0_f32);
                            let sz_note = loaded
                                .total_bytes
                                .map(|sz| format!(" · {} total", format_bytes(sz)))
                                .unwrap_or_default();
                            ui.label(
                                RichText::new(format!("Preview truncated{sz_note}"))
                                    .monospace()
                                    .size(10.0_f32)
                                    .color(p.muted),
                            );
                        }
                    }
                }
            }

            // Minimal footer: parent row already provides `▾` (hide) and `↗` (open viewer),
            // so keep ONLY `Stage ↗` when a visual delta revision is matched (plus compact
            // delta chips on the left in narrow shelves where the top path bar is omitted).
            if let Some(rev) = matched_rev {
                let extra_gap = (5.0_f32 - ui.spacing().item_spacing.y).max(0.0_f32);
                if extra_gap > 0.0_f32 {
                    ui.add_space(extra_gap);
                }
                let expand_lbl = if narrow {
                    "Stage ↗"
                } else {
                    "Expand on Stage ↗"
                };
                if narrow && !merge_into_inspector_bar && !delta_chips.is_empty() {
                    egui::Sides::new()
                        .height(20.0_f32)
                        .spacing(6.0_f32)
                        .shrink_left()
                        .show(
                            ui,
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 4.0_f32;
                                let mut used_w = 0.0_f32;
                                for (txt, col) in &delta_chips {
                                    let tw = measure_micro_tag_w(ui, txt);
                                    let needed =
                                        if used_w > 0.0_f32 { tw + 4.0_f32 } else { tw };
                                    if ui.available_width() + 0.5_f32 >= needed {
                                        micro_source_tag(ui, txt, *col);
                                        used_w += needed;
                                    }
                                }
                            },
                            |ui| {
                                if delta_pill_button(ui, expand_lbl, TEAL, false, true)
                                    .on_hover_text("Expand visual diff on Stage Canvas")
                                    .clicked()
                                {
                                    delta_view.open_revision(
                                        rev.id,
                                        Some(rev.persona_id.clone()),
                                        true,
                                    );
                                }
                            },
                        );
                } else {
                    ui.allocate_ui_with_layout(
                        vec2(inner_w, 20.0_f32),
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            if delta_pill_button(ui, expand_lbl, TEAL, false, true)
                                .on_hover_text("Expand visual diff on Stage Canvas")
                                .clicked()
                            {
                                delta_view.open_revision(
                                    rev.id,
                                    Some(rev.persona_id.clone()),
                                    true,
                                );
                            }
                        },
                    );
                }
            }
        })
        .response;

    let sr = shelf_resp.rect;
    if sr.height() > 10.0_f32 {
        let spine = egui::Rect::from_min_max(
            pos2(sr.left() + 2.0_f32, sr.top() + 4.0_f32),
            pos2(sr.left() + 4.0_f32, sr.bottom() - 4.0_f32),
        );
        ui.painter().rect_filled(
            spine,
            egui::CornerRadius::same(1),
            p.ink_on(spine_tone, p.field).gamma_multiply(0.72_f32),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quick_peek_non_text_ext_preflight_skips_blob_read() {
        // Passing a nonexistent workspace root proves `load_quick_peek` returns
        // a Binary summary BEFORE touching SQLite or CAS blob bytes.
        let missing_root = Path::new("/nonexistent-quick-peek-workspace-root");
        let pdf = load_quick_peek(
            missing_root,
            "object:sha256:deadbeef",
            "reports/final_board.pdf",
            "application/pdf",
            Some(2),
            Some(4_096),
        );
        match pdf.body {
            QuickPeekBody::Binary { summary } => {
                assert!(summary.contains("application/pdf"));
                assert!(summary.contains("v2"));
            }
            _ => panic!("expected Binary preflight result without opening disk/SQLite"),
        }
        assert_eq!(pdf.total_bytes, Some(4_096));

        assert!(quick_peek_binary_preflight("images/diagram.PNG", "", None, Some(1024)).is_some());
        assert!(quick_peek_binary_preflight("pcb/inverter.kicad_pcb", "", None, None).is_some());
        assert!(quick_peek_binary_preflight("blob", "video/mp4", None, Some(8192)).is_some());

        // Text / markdown / code artifacts must NOT be short-circuited as binary.
        assert!(quick_peek_binary_preflight("reports/summary.md", "text/markdown", Some(1), Some(512)).is_none());
        assert!(quick_peek_binary_preflight("src/main.rs", "text/plain", None, Some(256)).is_none());
        assert!(quick_peek_binary_preflight("data/metrics.json", "application/json", None, Some(128)).is_none());
    }
}
