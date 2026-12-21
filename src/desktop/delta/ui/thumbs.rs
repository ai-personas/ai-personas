//! Miniature visual delta thumbnail painters (`30×18px` → `238×96px+`).
//!
//! Three purposeful responsive tiers backed strictly by real revision and delta data:
//! - **Real Visual Media** (`Image`, `Kicad`, or `PreviewPayload::thumb_rgba` e.g. PDF page 1):
//!   renders genuine raster/SVG heatmaps, KiCad vector diffs, or paper-framed PDF page-1 rasters.
//! - **Tier S (`w < 64 || h < 34`)** for non-visual formats: sleek tinted Micro Delta Plaque
//!   with left 2.5px format-color bar and crisp mono format + quantitative delta.
//! - **Tier M / L (`w >= 64 && h >= 34`)**: format-specific live preview cards (Markdown outline
//!   diff, Notebook cell execution strip, Code micro diff excerpt, Metrics/tabular KPI card,
//!   HTML browser chrome + title/diff, Archive manifest excerpt, Binary fingerprint card).

use super::metrics::{format_compact_number, metric_row_tone, short_metric_leaf};
use super::primitives::{
    aspect_fit_rect, format_byte_delta, format_byte_size, format_presentation_for,
    paint_checkerboard, paint_corner_pill_br, rev_format_presentation, UV_FULL,
};
use super::super::{
    service::DeltaService, ArchiveDeltaData, ChangeKind, CodeDeltaData, CodeHunkLine, DeltaResult,
    DeltaVisual, DocumentDeltaData, FileRevision, ImageDeltaData, MetricDeltaRow, MetricsDeltaData,
    PreviewBytes, RichPreviewDeltaData, SectionChangeKind,
};
use crate::desktop::{
    fmt::{short_path_leaf, truncate_chars_cow},
    renderers::{kicad::diff::paint_kicad_diff_thumbnail, FormatPresentation},
    theme,
};
use eframe::egui::{
    self, pos2, vec2, Color32, CornerRadius, FontId, Rect, Stroke, StrokeKind, Ui,
};
use std::sync::Arc;

// ---------------------------------------------------------------------------
// Zero-Allocation Stack Key & Clipped Text Primitives
// ---------------------------------------------------------------------------

struct StackKey<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> StackKey<N> {
    #[inline]
    fn new() -> Self {
        Self {
            buf: [0; N],
            len: 0,
        }
    }

    #[inline]
    fn push_str(&mut self, s: &str) {
        let avail = N.saturating_sub(self.len);
        if avail == 0 {
            return;
        }
        let bytes = s.as_bytes();
        if bytes.len() <= avail {
            self.buf[self.len..self.len + bytes.len()].copy_from_slice(bytes);
            self.len += bytes.len();
        } else {
            let mut cut = avail;
            while cut > 0 && !s.is_char_boundary(cut) {
                cut -= 1;
            }
            self.buf[self.len..self.len + cut].copy_from_slice(&bytes[..cut]);
            self.len += cut;
        }
    }

    #[inline]
    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

#[inline]
fn clip_painter(painter: &egui::Painter, rect: Rect) -> egui::Painter {
    painter.with_clip_rect(rect.intersect(painter.clip_rect()))
}

fn paint_line_left(
    painter: &egui::Painter,
    x: f32,
    cy: f32,
    max_w: f32,
    text: &str,
    font: FontId,
    color: Color32,
    mono: bool,
) -> f32 {
    if !max_w.is_finite() || max_w < 6.0_f32 || text.is_empty() {
        return 0.0_f32;
    }
    let char_w = font.size * if mono { 0.60_f32 } else { 0.52_f32 };
    if !char_w.is_finite() || char_w <= 0.0_f32 {
        return 0.0_f32;
    }
    let ratio = max_w / char_w;
    let max_chars = if ratio.is_finite() {
        ratio.floor().max(1.0_f32) as usize
    } else {
        1
    };
    let clipped = truncate_chars_cow(text, max_chars);
    let g = painter.layout_no_wrap(clipped.into_owned(), font, color);
    let gsz = g.size();
    let clip = Rect::from_min_max(pos2(x, cy - gsz.y), pos2(x + max_w, cy + gsz.y));
    clip_painter(painter, clip).galley(pos2(x, cy - gsz.y * 0.5_f32), g, color);
    gsz.x.min(max_w)
}

fn paint_line_right(
    painter: &egui::Painter,
    right_x: f32,
    cy: f32,
    max_w: f32,
    text: &str,
    font: FontId,
    color: Color32,
    mono: bool,
) -> f32 {
    if !max_w.is_finite() || max_w < 6.0_f32 || text.is_empty() {
        return 0.0_f32;
    }
    let char_w = font.size * if mono { 0.60_f32 } else { 0.52_f32 };
    if !char_w.is_finite() || char_w <= 0.0_f32 {
        return 0.0_f32;
    }
    let ratio = max_w / char_w;
    let max_chars = if ratio.is_finite() {
        ratio.floor().max(1.0_f32) as usize
    } else {
        1
    };
    let clipped = truncate_chars_cow(text, max_chars);
    let g = painter.layout_no_wrap(clipped.into_owned(), font, color);
    let gsz = g.size();
    let left_bound = right_x - max_w;
    let draw_x = (right_x - gsz.x).max(left_bound);
    let clip = Rect::from_min_max(pos2(left_bound, cy - gsz.y), pos2(right_x, cy + gsz.y));
    clip_painter(painter, clip).galley(pos2(draw_x, cy - gsz.y * 0.5_f32), g, color);
    gsz.x.min(max_w)
}

#[inline]
fn paint_left_accent_bar(painter: &egui::Painter, inner: Rect, color: Color32) -> f32 {
    let bar_w = 2.0_f32;
    let bar = Rect::from_min_size(inner.min, vec2(bar_w, inner.height().max(4.0_f32)));
    painter.rect_filled(bar, CornerRadius::same(1), color);
    bar.right() + 4.0_f32
}

// ---------------------------------------------------------------------------
// Public & Internal Entry Points (100% Backwards-Compatible Signatures)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn paint_delta_mini_thumb(
    ui: &mut Ui,
    rect: Rect,
    rev: &FileRevision,
    delta: Option<&DeltaResult>,
    service: &mut DeltaService,
    accent: Color32,
    p: theme::Palette,
    dark: bool,
) {
    paint_delta_mini_thumb_opts(ui, rect, rev, delta, service, accent, p, dark, true);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_delta_mini_thumb_opts(
    ui: &mut Ui,
    rect: Rect,
    rev: &FileRevision,
    delta: Option<&DeltaResult>,
    service: &mut DeltaService,
    _accent: Color32,
    p: theme::Palette,
    dark: bool,
    show_corner_stat: bool,
) {
    if !rect.is_finite()
        || rect.width() < 4.0_f32
        || rect.height() < 4.0_f32
        || !ui.is_rect_visible(rect)
    {
        return;
    }

    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    let corner = CornerRadius::same(4);
    let frame_border = if dark {
        p.hairline.lerp_to_gamma(p.border, 0.35_f32)
    } else {
        p.border.gamma_multiply(0.85_f32)
    };
    painter.rect(
        rect,
        corner,
        p.plinth,
        Stroke::new(0.8_f32, frame_border),
        StrokeKind::Inside,
    );

    let headline = delta.map_or("", |d| d.headline.as_str());

    // Priority 1 — Real Visual Media (renders at ALL sizes, including micro thumbnails).
    match delta.map(|d| &d.visual) {
        Some(DeltaVisual::Kicad(kdiff)) => {
            paint_kicad_diff_thumbnail(&painter, rect.shrink(2.0_f32), kdiff, dark);
            return;
        }
        Some(DeltaVisual::Image(img)) => {
            paint_image_mini_thumb(
                ui,
                &painter,
                rect,
                rev,
                delta,
                img,
                service,
                p,
                dark,
                show_corner_stat,
            );
            return;
        }
        Some(DeltaVisual::RichPreview(r)) => {
            if let Some(ref thumb) = r.preview.thumb_rgba {
                let pages = extract_pdf_page_count(&r.detail, headline);
                if paint_preview_thumb_image(
                    ui,
                    &painter,
                    rect,
                    rev,
                    thumb,
                    r.preview.probe.presentation,
                    pages,
                    service,
                    p,
                    dark,
                    show_corner_stat,
                ) {
                    return;
                }
            }
        }
        Some(DeltaVisual::Document(d)) => {
            if let Some(ref thumb) = d.preview.thumb_rgba {
                if paint_preview_thumb_image(
                    ui,
                    &painter,
                    rect,
                    rev,
                    thumb,
                    d.preview.probe.presentation,
                    None,
                    service,
                    p,
                    dark,
                    show_corner_stat,
                ) {
                    return;
                }
            }
        }
        _ => {}
    }

    // Priority 2 — Tier S Micro-Signifier (`w < 64 || h < 34`) for ALL non-visual formats.
    if rect.width() < 64.0_f32 || rect.height() < 34.0_f32 {
        paint_micro_delta_plaque(&painter, rect, rev, delta, p, dark);
        return;
    }

    // Priority 3 — Tier M / Tier L (`w >= 64 && h >= 34`) purposeful per-format cards.
    match delta.map(|d| &d.visual) {
        Some(DeltaVisual::Document(d)) => {
            if d.format_label.eq_ignore_ascii_case("Notebook") {
                paint_notebook_card(&painter, rect, d, p, dark);
            } else {
                paint_markdown_outline_card(&painter, rect, d, p);
            }
        }
        Some(DeltaVisual::Code(c)) => {
            paint_code_excerpt_card(&painter, rect, c, p, dark, show_corner_stat);
        }
        Some(DeltaVisual::Metrics(m)) => {
            let pres = m
                .preview
                .as_ref()
                .map(|pl| pl.probe.presentation)
                .unwrap_or_else(|| rev_format_presentation(rev));
            paint_metrics_card(&painter, rect, rev, m, pres, p);
        }
        Some(DeltaVisual::RichPreview(r)) => {
            paint_rich_preview_card(&painter, rect, rev, r, headline, p, dark, show_corner_stat);
        }
        Some(DeltaVisual::Archive(a)) => {
            paint_archive_manifest_card(&painter, rect, rev, a, p);
        }
        Some(DeltaVisual::SummaryOnly { detail }) => {
            paint_binary_fingerprint_card(&painter, rect, rev, Some(detail.as_str()), p);
        }
        None => {
            paint_binary_fingerprint_card(&painter, rect, rev, None, p);
        }
        Some(DeltaVisual::Kicad(_) | DeltaVisual::Image(_)) => {}
    }
}

/// Compact micro-plaque painter used by loading / unavailable / summary preview wells.
pub(super) fn paint_monogram_mini_thumb(
    painter: &egui::Painter,
    rect: Rect,
    rev: &FileRevision,
    _accent: Color32,
    p: theme::Palette,
    dark: bool,
) {
    if !rect.is_finite() || rect.width() < 4.0_f32 || rect.height() < 4.0_f32 {
        return;
    }
    paint_micro_delta_plaque(painter, rect, rev, None, p, dark);
}

// ---------------------------------------------------------------------------
// Real Visual Media: Image / SVG Heatmap & PDF Page-1 Raster
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn paint_image_mini_thumb(
    ui: &Ui,
    painter: &egui::Painter,
    rect: Rect,
    rev: &FileRevision,
    delta: Option<&DeltaResult>,
    img: &ImageDeltaData,
    service: &mut DeltaService,
    p: theme::Palette,
    dark: bool,
    show_corner_stat: bool,
) {
    let inner = rect.shrink(1.0_f32);
    if inner.width() < 2.0_f32 || inner.height() < 2.0_f32 {
        return;
    }

    let heat_img = if dark {
        img.heatmap_rgba.as_ref()
    } else {
        img.heatmap_light_rgba
            .as_ref()
            .or(img.heatmap_rgba.as_ref())
    };

    let mut key = StackKey::<256>::new();
    let target_img = if let Some(heat) = heat_img {
        let prev_tag = rev
            .previous
            .as_ref()
            .map_or("none", |s| s.blob_digest.as_str());
        key.push_str("delta-img:");
        key.push_str(prev_tag);
        key.push_str(":");
        key.push_str(&rev.current.blob_digest);
        key.push_str(if dark { ":heat-dark" } else { ":heat-light" });
        heat
    } else {
        key.push_str("delta-img:");
        key.push_str(&rev.current.blob_digest);
        key.push_str(":after");
        &img.after_rgba
    };

    let Some(tex) = service.get_or_upload_texture(ui.ctx(), key.as_str(), target_img) else {
        paint_micro_delta_plaque(painter, rect, rev, delta, p, dark);
        return;
    };

    let tex_sz = tex.size_vec2();
    let fit = aspect_fit_rect(inner, tex_sz.x, tex_sz.y);
    if fit.width() >= 24.0_f32 && fit.height() >= 18.0_f32 {
        paint_checkerboard(painter, fit, dark, 5.0_f32);
    }
    painter.image(tex.id(), fit, UV_FULL, Color32::WHITE);

    if let Some([x0, y0, x1, y1]) = img.changed_bbox_norm {
        if fit.width() >= 40.0_f32
            && fit.height() >= 26.0_f32
            && x0.is_finite()
            && y0.is_finite()
            && x1.is_finite()
            && y1.is_finite()
            && x1 > x0
            && y1 > y0
        {
            let bx0 = fit.left() + fit.width() * x0.clamp(0.0_f32, 1.0_f32);
            let by0 = fit.top() + fit.height() * y0.clamp(0.0_f32, 1.0_f32);
            let bx1 = fit.left() + fit.width() * x1.clamp(0.0_f32, 1.0_f32);
            let by1 = fit.top() + fit.height() * y1.clamp(0.0_f32, 1.0_f32);
            let br = Rect::from_min_max(pos2(bx0, by0), pos2(bx1, by1)).expand(1.0_f32);
            let bbox_col = p.ink_on(p.amber, p.plinth);
            painter.rect_stroke(
                br.intersect(fit),
                CornerRadius::same(2),
                Stroke::new(1.0_f32, bbox_col.gamma_multiply(0.92_f32)),
                StrokeKind::Inside,
            );
        }
    }

    // Suppress corner Δ pill when w < 54px so it never obscures small images.
    if show_corner_stat && rect.width() >= 54.0_f32 && rect.height() >= 24.0_f32 {
        if let Some(pct) = img.changed_pct.filter(|v| v.is_finite()) {
            let badge_txt = if rect.width() >= 76.0_f32 && rect.height() >= 34.0_f32 {
                if pct >= 10.0_f32 {
                    format!("Δ {pct:.0}%")
                } else {
                    format!("Δ {pct:.1}%")
                }
            } else {
                "Δ".to_owned()
            };
            let tone = if pct > 0.05_f32 { p.amber } else { p.muted };
            paint_corner_pill_br(painter, rect.shrink(3.0_f32), &badge_txt, tone, p, dark);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_preview_thumb_image(
    ui: &Ui,
    painter: &egui::Painter,
    rect: Rect,
    rev: &FileRevision,
    thumb: &Arc<egui::ColorImage>,
    pres: FormatPresentation,
    pdf_pages: Option<u32>,
    service: &mut DeltaService,
    p: theme::Palette,
    dark: bool,
    show_corner_stat: bool,
) -> bool {
    let inset = if rect.height() < 34.0_f32 {
        1.5_f32
    } else {
        2.5_f32
    };
    let inner = rect.shrink(inset);
    if inner.width() < 4.0_f32 || inner.height() < 4.0_f32 {
        return false;
    }

    let mut key = StackKey::<256>::new();
    key.push_str("delta-preview:");
    key.push_str(&rev.current.blob_digest);
    key.push_str(":thumb");

    let Some(tex) = service.get_or_upload_texture(ui.ctx(), key.as_str(), thumb) else {
        return false;
    };

    let tex_sz = tex.size_vec2();
    let fit = aspect_fit_rect(inner, tex_sz.x, tex_sz.y);

    // Subtle paper-sheet drop edge + white sheet backing for PDF/document page rasters.
    if fit.width() >= 18.0_f32 && fit.height() >= 16.0_f32 {
        let shadow_col = if dark {
            Color32::from_rgba_unmultiplied(0, 0, 0, 88)
        } else {
            Color32::from_rgba_unmultiplied(28, 25, 22, 34)
        };
        painter.rect_filled(
            fit.translate(vec2(1.0_f32, 1.0_f32)),
            CornerRadius::same(1),
            shadow_col,
        );
    }
    painter.rect_filled(fit, CornerRadius::same(1), Color32::WHITE);
    painter.image(tex.id(), fit, UV_FULL, Color32::WHITE);

    if fit.width() >= 16.0_f32 && fit.height() >= 14.0_f32 {
        let page_stroke = if dark {
            p.hairline.gamma_multiply(0.9_f32)
        } else {
            p.border
        };
        painter.rect_stroke(
            fit,
            CornerRadius::same(1),
            Stroke::new(0.75_f32, page_stroke),
            StrokeKind::Inside,
        );
    }

    if show_corner_stat && rect.width() >= 54.0_f32 && rect.height() >= 28.0_f32 {
        let badge = match pdf_pages {
            Some(pages) => format!("{pages}p"),
            None => pres.tag.to_owned(),
        };
        paint_corner_pill_br(painter, rect.shrink(2.5_f32), &badge, pres.color, p, dark);
    }
    true
}

// ---------------------------------------------------------------------------
// Tier S (`w < 64 || h < 34`): Sleek Tinted Micro Delta Plaque
// ---------------------------------------------------------------------------

fn compact_size_short(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = 1024 * 1024;
    const GB: u64 = 1024 * 1024 * 1024;
    if bytes >= GB {
        format!("{:.1}G", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        let v = bytes as f64 / MB as f64;
        if v >= 10.0 {
            format!("{v:.0}M")
        } else {
            format!("{v:.1}M")
        }
    } else if bytes >= KB {
        let v = bytes as f64 / KB as f64;
        if v >= 10.0 {
            format!("{v:.0}K")
        } else {
            format!("{v:.1}K")
        }
    } else {
        format!("{bytes}B")
    }
}

fn compact_line_stat(added: usize, removed: usize, p: theme::Palette) -> (String, Option<String>, Color32) {
    match (added, removed) {
        (a, r) if a > 0 && r > 0 => {
            let full = format!("+{a}\u{2212}{r}");
            let short = if a >= r {
                format!("+{a}")
            } else {
                format!("\u{2212}{r}")
            };
            let tone = if a >= r { theme::GREEN } else { theme::CORAL };
            (full, Some(short), tone)
        }
        (a, 0) if a > 0 => (format!("+{a}"), None, theme::GREEN),
        (0, r) if r > 0 => (format!("\u{2212}{r}"), None, theme::CORAL),
        _ => ("~0".to_owned(), None, p.muted),
    }
}

fn compact_archive_stat(
    is_new: bool,
    a: &ArchiveDeltaData,
    p: theme::Palette,
) -> (String, Option<String>, Color32) {
    let n_add = a.added.len();
    let n_mod = a.modified.len();
    let n_del = a.removed.len();
    if is_new && n_add > 0 {
        (format!("+{n_add}"), None, theme::GREEN)
    } else if n_add > 0 && n_mod == 0 && n_del == 0 {
        (format!("+{n_add}"), None, theme::GREEN)
    } else if n_del > 0 && n_add == 0 && n_mod == 0 {
        (format!("\u{2212}{n_del}"), None, theme::CORAL)
    } else {
        let total = n_add.saturating_add(n_mod).saturating_add(n_del);
        if total > 0 {
            (format!("~{total}"), None, p.amber)
        } else {
            (format!("={}", a.unchanged), None, p.muted)
        }
    }
}

fn compact_delta_stat(
    rev: &FileRevision,
    delta: Option<&DeltaResult>,
    p: theme::Palette,
) -> Option<(String, Option<String>, Color32)> {
    let is_new = rev.previous.is_none();
    if let Some(res) = delta {
        match &res.visual {
            DeltaVisual::Code(c) => {
                return Some(compact_line_stat(c.added_lines, c.removed_lines, p));
            }
            DeltaVisual::Document(d) => {
                if d.format_label.eq_ignore_ascii_case("Notebook") {
                    let n_add = d.added_sections.len();
                    let n_mod = d.modified_sections.len();
                    let n_del = d.removed_sections.len();
                    let total = n_add.saturating_add(n_mod).saturating_add(n_del);
                    if is_new && n_add > 0 {
                        return Some((format!("+{n_add}c"), Some(format!("+{n_add}")), theme::GREEN));
                    } else if n_add > 0 && n_mod == 0 && n_del == 0 {
                        return Some((format!("+{n_add}"), None, theme::GREEN));
                    } else if n_del > 0 && n_add == 0 && n_mod == 0 {
                        return Some((format!("\u{2212}{n_del}"), None, theme::CORAL));
                    } else if total > 0 {
                        return Some((format!("~{total}"), None, p.amber));
                    }
                }
                if d.added_lines > 0 || d.removed_lines > 0 {
                    return Some(compact_line_stat(d.added_lines, d.removed_lines, p));
                }
                let sec = d
                    .added_sections
                    .len()
                    .saturating_add(d.modified_sections.len())
                    .saturating_add(d.removed_sections.len());
                if sec > 0 {
                    return Some((format!("§{sec}"), None, p.purple));
                }
            }
            DeltaVisual::Metrics(m) => {
                if let Some((r0, r1)) = m.row_delta {
                    if is_new {
                        return Some((format!("{r1}r"), None, theme::GREEN));
                    }
                    if r1 > r0 {
                        let d_rows = r1 - r0;
                        return Some((format!("+{d_rows}r"), Some(format!("+{d_rows}")), theme::GREEN));
                    }
                    if r1 < r0 {
                        let d_rows = r0 - r1;
                        return Some((
                            format!("\u{2212}{d_rows}r"),
                            Some(format!("\u{2212}{d_rows}")),
                            theme::CORAL,
                        ));
                    }
                    if m.modified_keys > 0 {
                        return Some((format!("~{}", m.modified_keys), None, p.amber));
                    }
                    return Some((format!("{r1}r"), None, p.muted));
                }
                if is_new && m.added_keys > 0 {
                    return Some((format!("+{}", m.added_keys), None, theme::GREEN));
                }
                if m.modified_keys > 0 {
                    return Some((format!("~{}", m.modified_keys), None, p.amber));
                }
                if m.added_keys > 0 {
                    return Some((format!("+{}", m.added_keys), None, theme::GREEN));
                }
                if m.removed_keys > 0 {
                    return Some((format!("\u{2212}{}", m.removed_keys), None, theme::CORAL));
                }
                if !m.rows.is_empty() {
                    return Some((format!("~{}", m.rows.len()), None, p.amber));
                }
            }
            DeltaVisual::Archive(a) => {
                return Some(compact_archive_stat(is_new, a, p));
            }
            DeltaVisual::RichPreview(r) => {
                if let Some(c) = &r.secondary_hunks {
                    if c.added_lines > 0 || c.removed_lines > 0 {
                        return Some(compact_line_stat(c.added_lines, c.removed_lines, p));
                    }
                }
                if let Some(a) = &r.secondary_archive {
                    return Some(compact_archive_stat(is_new, a, p));
                }
                if let Some(pages) = extract_pdf_page_count(&r.detail, &res.headline) {
                    return Some((format!("{pages}p"), None, theme::TEAL));
                }
            }
            DeltaVisual::Image(img) => {
                if let Some(pct) = img.changed_pct.filter(|v| v.is_finite()) {
                    let s = if pct >= 10.0_f32 {
                        format!("Δ{pct:.0}%")
                    } else {
                        format!("Δ{pct:.1}%")
                    };
                    return Some((s, Some("Δ".to_owned()), p.amber));
                }
            }
            DeltaVisual::Kicad(_) | DeltaVisual::SummaryOnly { .. } => {}
        }
    }

    if let Some(bd) = rev.byte_delta() {
        if bd > 0 {
            return Some((format!("+{}", compact_size_short(bd as u64)), None, theme::GREEN));
        } else if bd < 0 {
            return Some((
                format!("\u{2212}{}", compact_size_short(bd.unsigned_abs())),
                None,
                theme::CORAL,
            ));
        } else if let Some(sz) = rev.current.bytes {
            return Some((compact_size_short(sz), None, p.muted));
        }
    } else if let Some(sz) = rev.current.bytes {
        let tone = if is_new { theme::GREEN } else { p.muted };
        return Some((compact_size_short(sz), None, tone));
    }

    match rev.change_kind {
        ChangeKind::Created | ChangeKind::PathRecreated => Some(("NEW".to_owned(), None, theme::GREEN)),
        ChangeKind::Retired => Some(("DEL".to_owned(), None, theme::CORAL)),
        _ => None,
    }
}

fn paint_micro_delta_plaque(
    painter: &egui::Painter,
    rect: Rect,
    rev: &FileRevision,
    delta: Option<&DeltaResult>,
    p: theme::Palette,
    dark: bool,
) {
    let pres = format_presentation_for(rev, delta);
    let bg = p
        .plinth
        .lerp_to_gamma(pres.color, if dark { 0.11_f32 } else { 0.075_f32 });
    painter.rect_filled(rect.shrink(0.8_f32), CornerRadius::same(3), bg);

    let bar_w = if rect.width() < 34.0_f32 {
        2.0_f32
    } else {
        2.5_f32
    };
    let bar_col = p.ink_on(pres.color, bg);
    let bar = Rect::from_min_size(
        pos2(rect.left() + 1.5_f32, rect.top() + 2.0_f32),
        vec2(bar_w, (rect.height() - 4.0_f32).max(4.0_f32)),
    );
    painter.rect_filled(bar, CornerRadius::same(1), bar_col);

    let content = Rect::from_min_max(
        pos2(bar.right() + 2.5_f32, rect.top() + 1.5_f32),
        pos2(rect.right() - 2.0_f32, rect.bottom() - 1.5_f32),
    );
    if content.width() < 6.0_f32 || content.height() < 6.0_f32 {
        return;
    }

    let stat = compact_delta_stat(rev, delta, p);
    let prefer_inline =
        rect.height() < 22.0_f32 || (rect.width() >= 68.0_f32 && rect.height() < 34.0_f32);
    let tag_sz = if rect.height() < 20.0_f32 {
        7.8_f32
    } else if rect.height() < 28.0_f32 {
        8.2_f32
    } else {
        8.8_f32
    };
    let stat_sz = if rect.height() < 20.0_f32 {
        7.6_f32
    } else if rect.height() < 28.0_f32 {
        8.0_f32
    } else {
        8.5_f32
    };

    let tag_font = FontId::new(tag_sz, theme::font_mono_bold());
    let tag_g = painter.layout_no_wrap(pres.tag.to_owned(), tag_font, bar_col);

    if prefer_inline {
        let cy = content.center().y;
        if let Some((ref primary, ref fallback, tone)) = stat {
            let stat_ink = p.ink_on(tone, bg);
            let gap = 3.0_f32;
            let primary_g =
                painter.layout_no_wrap(primary.clone(), FontId::monospace(stat_sz), stat_ink);
            let chosen_g = if tag_g.size().x + gap + primary_g.size().x <= content.width() {
                Some(primary_g)
            } else if let Some(fb) = fallback {
                let fb_g =
                    painter.layout_no_wrap(fb.clone(), FontId::monospace(stat_sz), stat_ink);
                if tag_g.size().x + gap + fb_g.size().x <= content.width() {
                    Some(fb_g)
                } else {
                    None
                }
            } else {
                None
            };
            if let Some(sg) = chosen_g {
                let total_w = tag_g.size().x + gap + sg.size().x;
                let sx = (content.center().x - total_w * 0.5_f32).max(content.left());
                let tx_w = tag_g.size().x;
                let cp = clip_painter(painter, content);
                cp.galley(pos2(sx, cy - tag_g.size().y * 0.5_f32), tag_g, bar_col);
                cp.galley(
                    pos2(sx + tx_w + gap, cy - sg.size().y * 0.5_f32),
                    sg,
                    stat_ink,
                );
                return;
            }
        }
        let sx = (content.center().x - tag_g.size().x * 0.5_f32).max(content.left());
        clip_painter(painter, content).galley(
            pos2(sx, cy - tag_g.size().y * 0.5_f32),
            tag_g,
            bar_col,
        );
        return;
    }

    // Stacked 2-line plaque (e.g. 38×24, 44×24, 48×32): `MD` over `+111`.
    if let Some((ref primary, ref fallback, tone)) = stat {
        let stat_ink = p.ink_on(tone, bg);
        let primary_g =
            painter.layout_no_wrap(primary.clone(), FontId::monospace(stat_sz), stat_ink);
        let stat_g = if primary_g.size().x <= content.width() {
            primary_g
        } else if let Some(fb) = fallback {
            painter.layout_no_wrap(fb.clone(), FontId::monospace(stat_sz), stat_ink)
        } else {
            let raw_c = content.width() / (stat_sz * 0.60_f32);
            let max_c = if raw_c.is_finite() {
                raw_c.floor().max(2.0_f32) as usize
            } else {
                2
            };
            let clipped = truncate_chars_cow(primary, max_c);
            painter.layout_no_wrap(clipped.into_owned(), FontId::monospace(stat_sz), stat_ink)
        };

        let half_sep = (content.height() * 0.23_f32).min(7.5_f32);
        let cy = content.center().y;
        let top_y = cy - half_sep;
        let bot_y = cy + half_sep;
        let cp = clip_painter(painter, content);
        let tag_x = (content.left() + 1.0_f32).min(content.right());
        cp.galley(pos2(tag_x, top_y - tag_g.size().y * 0.5_f32), tag_g, bar_col);
        cp.galley(pos2(tag_x, bot_y - stat_g.size().y * 0.5_f32), stat_g, stat_ink);
    } else {
        let sx = (content.center().x - tag_g.size().x * 0.5_f32).max(content.left());
        let cy = content.center().y;
        clip_painter(painter, content).galley(
            pos2(sx, cy - tag_g.size().y * 0.5_f32),
            tag_g,
            bar_col,
        );
    }
}

// ---------------------------------------------------------------------------
// Tier M & L Archetype 1: Markdown Editorial Outline Diff Card
// ---------------------------------------------------------------------------

fn clean_markdown_prose_excerpt(raw: &str) -> &str {
    let mut s = raw.trim();
    if s.starts_with("```") || s.starts_with("~~~") {
        return "";
    }
    if s.len() >= 3 && s.bytes().all(|b| matches!(b, b'-' | b'*' | b'_' | b'=' | b' ')) {
        return "";
    }
    loop {
        if let Some(rest) = s.strip_prefix('#') {
            s = rest.trim_start_matches('#').trim_start();
        } else if let Some(rest) = s.strip_prefix("> ") {
            s = rest.trim_start();
        } else if let Some(rest) = s.strip_prefix("- ").or_else(|| s.strip_prefix("* ")) {
            s = rest.trim_start();
        } else {
            break;
        }
    }
    s
}

fn paint_markdown_outline_card(
    painter: &egui::Painter,
    rect: Rect,
    d: &DocumentDeltaData,
    p: theme::Palette,
) {
    let inner = rect.shrink2(vec2(4.0_f32, 3.5_f32));
    if inner.width() < 12.0_f32 || inner.height() < 12.0_f32 {
        return;
    }

    let accent_ink = p.ink_on(d.preview.probe.presentation.color, p.plinth);
    let text_x = paint_left_accent_bar(painter, inner, accent_ink);
    let content_w = (inner.right() - text_x).max(8.0_f32);

    // Reserve bottom 2px proportional emerald/coral add-del balance strip.
    let bar_h = 2.0_f32;
    let bar_y = inner.bottom() - bar_h;
    let list_bottom = (bar_y - 2.5_f32).max(inner.top() + 8.0_f32);
    let list_h = (list_bottom - inner.top()).max(8.0_f32);

    let text_sz = if rect.height() >= 66.0_f32 && rect.width() >= 140.0_f32 {
        9.4_f32
    } else if rect.width() >= 96.0_f32 {
        8.7_f32
    } else {
        8.1_f32
    };
    let row_pitch = if rect.height() >= 66.0_f32 {
        13.2_f32
    } else if rect.height() >= 48.0_f32 {
        11.6_f32
    } else {
        10.4_f32
    };
    let max_rows = ((list_h / row_pitch).floor() as usize).clamp(2, 4);

    // Collect up to 4 real changed section headings without heap Vec allocation.
    let mut items: [(&str, Color32, &str, bool); 4] = [("", Color32::TRANSPARENT, "", false); 4];
    let mut count = 0usize;

    for s in &d.modified_sections {
        if count >= max_rows {
            break;
        }
        items[count] = ("~", p.amber, s.as_str(), true);
        count += 1;
    }
    for s in &d.added_sections {
        if count >= max_rows {
            break;
        }
        items[count] = ("+", theme::GREEN, s.as_str(), true);
        count += 1;
    }
    for s in &d.removed_sections {
        if count >= max_rows {
            break;
        }
        items[count] = ("\u{2212}", theme::CORAL, s.as_str(), true);
        count += 1;
    }

    // Fallback for headingless Markdown: real changed prose lines from `d.hunks`.
    if count == 0 {
        for h in &d.hunks {
            if count >= max_rows {
                break;
            }
            if h.kind == 0 {
                continue;
            }
            let cleaned = clean_markdown_prose_excerpt(&h.text);
            if cleaned.is_empty() {
                continue;
            }
            let (sym, tone) = if h.kind > 0 {
                ("+", theme::GREEN)
            } else {
                ("\u{2212}", theme::CORAL)
            };
            items[count] = (sym, tone, cleaned, false);
            count += 1;
        }
    }

    if count == 0 {
        let cy = inner.top() + list_h * 0.5_f32;
        paint_line_left(
            painter,
            text_x,
            cy,
            content_w,
            "Markdown updated",
            FontId::proportional(text_sz),
            p.muted,
            false,
        );
    } else {
        let actual_pitch = (list_h / count as f32).min(row_pitch + 2.5_f32);
        let top_pad = ((list_h - actual_pitch * count as f32) * 0.5_f32).max(0.0_f32);
        let sym_w = if text_sz >= 9.0_f32 { 8.5_f32 } else { 7.5_f32 };

        for (i, &(sym, tone, title, is_heading)) in items[..count].iter().enumerate() {
            let cy = inner.top() + top_pad + (i as f32 + 0.5_f32) * actual_pitch;
            let sym_ink = p.ink_on(tone, p.plinth);
            let sym_g = painter.layout_no_wrap(
                sym.to_owned(),
                FontId::new(text_sz, theme::font_mono_bold()),
                sym_ink,
            );
            painter.galley(pos2(text_x, cy - sym_g.size().y * 0.5_f32), sym_g, sym_ink);

            let title_font = if is_heading {
                FontId::new(text_sz, theme::font_medium())
            } else {
                FontId::proportional(text_sz)
            };
            let title_col = if sym == "\u{2212}" { p.muted } else { p.text };
            paint_line_left(
                painter,
                text_x + sym_w,
                cy,
                (content_w - sym_w).max(6.0_f32),
                title,
                title_font,
                title_col,
                false,
            );
        }
    }

    // Bottom 2px proportional emerald/coral add-del balance strip.
    let bar_track = Rect::from_min_size(pos2(text_x, bar_y), vec2(content_w, bar_h));
    painter.rect_filled(
        bar_track,
        CornerRadius::same(1),
        p.hairline.gamma_multiply(0.55_f32),
    );
    let total_lines = d.added_lines.saturating_add(d.removed_lines);
    if total_lines > 0 {
        let gap = if d.added_lines > 0 && d.removed_lines > 0 {
            1.5_f32
        } else {
            0.0_f32
        };
        let avail = if content_w.is_finite() {
            (content_w - gap).max(2.0_f32)
        } else {
            2.0_f32
        };
        let min_seg = 3.0_f32.min(avail);
        let add_w = if d.added_lines > 0 {
            let raw = (d.added_lines as f32 / total_lines as f32) * avail;
            if raw.is_finite() {
                raw.clamp(min_seg, avail)
            } else {
                min_seg
            }
        } else {
            0.0_f32
        };
        let del_w = if d.removed_lines > 0 {
            let raw = avail - add_w;
            if raw.is_finite() {
                raw.clamp(min_seg, avail)
            } else {
                min_seg
            }
        } else {
            0.0_f32
        };
        if add_w > 0.0_f32 {
            painter.rect_filled(
                Rect::from_min_size(pos2(text_x, bar_y), vec2(add_w, bar_h)),
                CornerRadius::same(1),
                p.ink_on(theme::GREEN, p.plinth),
            );
        }
        if del_w > 0.0_f32 {
            painter.rect_filled(
                Rect::from_min_size(pos2(text_x + content_w - del_w, bar_y), vec2(del_w, bar_h)),
                CornerRadius::same(1),
                p.ink_on(theme::CORAL, p.plinth),
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Tier M & L Archetype 2: Jupyter Notebook Cell Execution Strip
// ---------------------------------------------------------------------------

fn parse_notebook_cell_label<'a>(
    raw: &'a str,
    p: theme::Palette,
) -> (&'static str, Color32, &'a str, bool) {
    let trimmed = raw.trim();
    let has_out = trimmed.ends_with("(+output)") || trimmed.ends_with("(output)");
    let body = trimmed
        .strip_suffix("(+output)")
        .or_else(|| trimmed.strip_suffix("(output)"))
        .unwrap_or(trimmed)
        .trim_end();

    let (base_tag, base_col, label, is_md) = if let Some(r) = body.strip_prefix("[md]") {
        ("Md", p.purple, r.trim_start(), true)
    } else if let Some(r) = body.strip_prefix("[code]") {
        ("In", theme::TEAL, r.trim_start(), false)
    } else if let Some(r) = body.strip_prefix("[raw]") {
        ("Raw", p.muted, r.trim_start(), false)
    } else {
        ("In", theme::TEAL, body, false)
    };

    let clean_label = if label.is_empty() { "cell" } else { label };
    if has_out {
        ("Out", p.amber, clean_label, false)
    } else {
        (base_tag, base_col, clean_label, is_md)
    }
}

fn paint_notebook_card(
    painter: &egui::Painter,
    rect: Rect,
    d: &DocumentDeltaData,
    p: theme::Palette,
    dark: bool,
) {
    let inner = rect.shrink2(vec2(3.5_f32, 3.0_f32));
    if inner.width() < 16.0_f32 || inner.height() < 12.0_f32 {
        return;
    }

    let text_sz = if rect.height() >= 66.0_f32 && rect.width() >= 140.0_f32 {
        9.1_f32
    } else if rect.width() >= 96.0_f32 {
        8.5_f32
    } else {
        8.0_f32
    };
    let row_pitch = if rect.height() >= 66.0_f32 {
        13.5_f32
    } else if rect.height() >= 48.0_f32 {
        11.8_f32
    } else {
        10.8_f32
    };
    let max_rows = ((inner.height() / row_pitch).floor() as usize).clamp(2, 4);

    // (tag, tag_col, change_tone, label, is_md, is_removed)
    let mut rows: [(&'static str, Color32, Color32, &str, bool, bool); 4] =
        [("", Color32::TRANSPARENT, Color32::TRANSPARENT, "", false, false); 4];
    let mut count = 0usize;

    if !d.section_markers.is_empty() {
        for m in &d.section_markers {
            if count >= max_rows {
                break;
            }
            let change_tone = match m.kind {
                SectionChangeKind::Added => theme::GREEN,
                SectionChangeKind::Modified => p.amber,
            };
            let (tag, tag_col, label, is_md) = parse_notebook_cell_label(&m.title, p);
            rows[count] = (tag, tag_col, change_tone, label, is_md, false);
            count += 1;
        }
    } else {
        for s in &d.modified_sections {
            if count >= max_rows {
                break;
            }
            let (tag, tag_col, label, is_md) = parse_notebook_cell_label(s, p);
            rows[count] = (tag, tag_col, p.amber, label, is_md, false);
            count += 1;
        }
        for s in &d.added_sections {
            if count >= max_rows {
                break;
            }
            let (tag, tag_col, label, is_md) = parse_notebook_cell_label(s, p);
            rows[count] = (tag, tag_col, theme::GREEN, label, is_md, false);
            count += 1;
        }
    }
    for s in &d.removed_sections {
        if count >= max_rows {
            break;
        }
        let (tag, tag_col, label, is_md) = parse_notebook_cell_label(s, p);
        rows[count] = (tag, tag_col, theme::CORAL, label, is_md, true);
        count += 1;
    }

    if count == 0 {
        // Fallback: changed lines from flattened notebook source hunks.
        for h in &d.hunks {
            if count >= max_rows {
                break;
            }
            if h.kind == 0 {
                continue;
            }
            let t = h.text.trim();
            if t.is_empty() || t.starts_with("# %%") {
                continue;
            }
            let tone = if h.kind > 0 { theme::GREEN } else { theme::CORAL };
            rows[count] = ("In", theme::TEAL, tone, t, false, h.kind < 0);
            count += 1;
        }
    }

    if count == 0 {
        paint_line_left(
            painter,
            inner.left() + 2.0_f32,
            inner.center().y,
            inner.width() - 4.0_f32,
            "Notebook updated",
            FontId::proportional(text_sz),
            p.muted,
            false,
        );
        return;
    }

    let actual_pitch = (inner.height() / count as f32).min(row_pitch + 2.5_f32);
    let top_pad = ((inner.height() - actual_pitch * count as f32) * 0.5_f32).max(0.0_f32);
    let tag_w = if rect.width() >= 110.0_f32 {
        21.0_f32
    } else {
        18.5_f32
    };
    let tag_sz = if rect.width() >= 110.0_f32 {
        7.8_f32
    } else {
        7.3_f32
    };

    for (i, &(tag, tag_col, change_tone, label, is_md, is_removed)) in
        rows[..count].iter().enumerate()
    {
        let cy = inner.top() + top_pad + (i as f32 + 0.5_f32) * actual_pitch;
        let raw_pill_h = actual_pitch - 1.8_f32;
        let pill_h = if raw_pill_h.is_finite() {
            raw_pill_h.clamp(8.5_f32, 11.5_f32)
        } else {
            8.5_f32
        };

        // 1.5px change-kind status tick at left edge.
        let tick = Rect::from_min_size(
            pos2(inner.left(), cy - pill_h * 0.45_f32),
            vec2(1.8_f32, pill_h * 0.90_f32),
        );
        painter.rect_filled(tick, CornerRadius::same(1), p.ink_on(change_tone, p.plinth));

        // Distinct cell-type micro-tag pill (`In` teal, `Md` purple, `Out` amber).
        let pill_x = tick.right() + 2.5_f32;
        let pill_r = Rect::from_min_size(pos2(pill_x, cy - pill_h * 0.5_f32), vec2(tag_w, pill_h));
        let pill_bg = p
            .plinth
            .lerp_to_gamma(tag_col, if dark { 0.20_f32 } else { 0.13_f32 });
        let pill_ink = p.ink_on(tag_col, pill_bg);
        painter.rect_filled(pill_r, CornerRadius::same(2), pill_bg);
        let tg = painter.layout_no_wrap(
            tag.to_owned(),
            FontId::new(tag_sz, theme::font_mono_bold()),
            pill_ink,
        );
        painter.galley(
            pos2(
                pill_r.center().x - tg.size().x * 0.5_f32,
                pill_r.center().y - tg.size().y * 0.5_f32,
            ),
            tg,
            pill_ink,
        );

        let lbl_x = pill_r.right() + 3.5_f32;
        let lbl_w = (inner.right() - lbl_x).max(6.0_f32);
        let lbl_col = if is_removed { p.muted } else { p.text };
        let lbl_font = if is_md {
            FontId::new(text_sz, theme::font_medium())
        } else {
            FontId::monospace(text_sz)
        };
        paint_line_left(painter, lbl_x, cy, lbl_w, label, lbl_font, lbl_col, !is_md);
    }
}

// ---------------------------------------------------------------------------
// Tier M & L Archetype 3: Code Micro Diff Excerpt Card
// ---------------------------------------------------------------------------

fn select_code_excerpt_lines<'a>(
    hunks: &'a [CodeHunkLine],
    max_lines: usize,
    skip_html_boilerplate: bool,
    out: &mut [Option<&'a CodeHunkLine>; 4],
) -> usize {
    let cap = max_lines.min(4);
    let mut picked_idx = [usize::MAX; 4];
    let mut count = 0usize;

    // Pass 1: salient changed lines (non-empty, >= 2 chars, optionally non-boilerplate).
    for (idx, line) in hunks.iter().enumerate() {
        if count >= cap {
            break;
        }
        if line.kind == 0 {
            continue;
        }
        let t = line.text.trim();
        if t.len() < 2 {
            continue;
        }
        if skip_html_boilerplate && is_html_boilerplate_line(t) {
            continue;
        }
        out[count] = Some(line);
        picked_idx[count] = idx;
        count += 1;
    }

    // Pass 2: any remaining non-empty changed lines.
    if count < cap {
        for (idx, line) in hunks.iter().enumerate() {
            if count >= cap {
                break;
            }
            if line.kind == 0 || line.text.trim().is_empty() {
                continue;
            }
            if picked_idx[..count].contains(&idx) {
                continue;
            }
            out[count] = Some(line);
            picked_idx[count] = idx;
            count += 1;
        }
    }

    // Pass 3: non-empty context lines if diff has fewer changed lines than slots.
    if count < cap {
        for (idx, line) in hunks.iter().enumerate() {
            if count >= cap {
                break;
            }
            if line.text.trim().is_empty() {
                continue;
            }
            if picked_idx[..count].contains(&idx) {
                continue;
            }
            out[count] = Some(line);
            picked_idx[count] = idx;
            count += 1;
        }
    }

    count
}

fn paint_code_excerpt_rows(
    painter: &egui::Painter,
    area: Rect,
    lines: &[Option<&CodeHunkLine>],
    code_sz: f32,
    p: theme::Palette,
    dark: bool,
) {
    let count = lines.len();
    if count == 0 || area.width() < 12.0_f32 || area.height() < 8.0_f32 {
        return;
    }
    let pitch = (area.height() / count as f32).min(code_sz + 4.4_f32);
    let top_pad = ((area.height() - pitch * count as f32) * 0.5_f32).max(0.0_f32);
    let row_h = (pitch - 1.0_f32).max(9.0_f32);
    let sign_w = if code_sz >= 8.8_f32 { 8.0_f32 } else { 7.0_f32 };

    for (i, opt_line) in lines.iter().enumerate() {
        let Some(line) = opt_line else { continue };
        let cy = area.top() + top_pad + (i as f32 + 0.5_f32) * pitch;
        let row_r = Rect::from_min_size(
            pos2(area.left(), cy - row_h * 0.5_f32),
            vec2(area.width(), row_h),
        );

        let (row_bg, gutter_col, sign, text_col) = if line.kind > 0 {
            let bg = p
                .plinth
                .lerp_to_gamma(theme::GREEN, if dark { 0.13_f32 } else { 0.10_f32 });
            (
                Some(bg),
                p.ink_on(theme::GREEN, bg),
                "+",
                p.ink_on(p.text, bg),
            )
        } else if line.kind < 0 {
            let bg = p
                .plinth
                .lerp_to_gamma(theme::CORAL, if dark { 0.13_f32 } else { 0.10_f32 });
            (
                Some(bg),
                p.ink_on(theme::CORAL, bg),
                "\u{2212}",
                p.ink_on(p.text, bg).lerp_to_gamma(p.muted, 0.20_f32),
            )
        } else {
            (None, p.hairline, " ", p.muted)
        };

        if let Some(bg) = row_bg {
            painter.rect_filled(row_r, CornerRadius::same(1), bg);
        }

        // Crisp 2px gutter tick.
        let tick = Rect::from_min_size(row_r.min, vec2(2.0_f32, row_h));
        painter.rect_filled(tick, CornerRadius::same(1), gutter_col);

        let sign_x = tick.right() + 2.5_f32;
        if sign != " " {
            let sg = painter.layout_no_wrap(
                sign.to_owned(),
                FontId::new(code_sz, theme::font_mono_bold()),
                gutter_col,
            );
            painter.galley(pos2(sign_x, cy - sg.size().y * 0.5_f32), sg, gutter_col);
        }

        let code_x = sign_x + sign_w;
        let code_w = (area.right() - code_x - 1.5_f32).max(6.0_f32);
        let excerpt = line.text.trim();
        paint_line_left(
            painter,
            code_x,
            cy,
            code_w,
            excerpt,
            FontId::monospace(code_sz),
            text_col,
            true,
        );
    }
}

fn paint_code_excerpt_card(
    painter: &egui::Painter,
    rect: Rect,
    c: &CodeDeltaData,
    p: theme::Palette,
    dark: bool,
    show_corner_stat: bool,
) {
    let inner = rect.shrink2(vec2(3.5_f32, 3.0_f32));
    if inner.width() < 12.0_f32 || inner.height() < 10.0_f32 {
        return;
    }

    let code_sz = if rect.width() >= 120.0_f32 && rect.height() >= 54.0_f32 {
        9.0_f32
    } else if rect.width() >= 84.0_f32 {
        8.5_f32
    } else {
        8.0_f32
    };
    let row_pitch = (code_sz + 3.0_f32).max(10.8_f32);

    let mut body_top = inner.top();

    // Optional muted top symbol line `ƒ <sym>` when changed symbols exist and height permits.
    if !c.changed_symbols.is_empty() && inner.height() >= row_pitch * 2.55_f32 {
        let hdr_h = row_pitch;
        let cy = body_top + hdr_h * 0.5_f32;
        let mut sym_right = inner.right();

        if show_corner_stat
            && inner.width() >= 112.0_f32
            && (c.added_lines > 0 || c.removed_lines > 0)
        {
            let stat_sz = (code_sz - 0.4_f32).max(7.8_f32);
            if c.removed_lines > 0 {
                let del_s = format!("\u{2212}{}", c.removed_lines);
                let w = paint_line_right(
                    painter,
                    sym_right,
                    cy,
                    36.0_f32,
                    &del_s,
                    FontId::monospace(stat_sz),
                    p.ink_on(theme::CORAL, p.plinth),
                    true,
                );
                sym_right -= w + 4.0_f32;
            }
            if c.added_lines > 0 {
                let add_s = format!("+{}", c.added_lines);
                let w = paint_line_right(
                    painter,
                    sym_right,
                    cy,
                    36.0_f32,
                    &add_s,
                    FontId::monospace(stat_sz),
                    p.ink_on(theme::GREEN, p.plinth),
                    true,
                );
                sym_right -= w + 5.0_f32;
            }
        }

        let fn_ink = p.ink_on(p.blue, p.plinth);
        let fn_g = painter.layout_no_wrap(
            "ƒ".to_owned(),
            FontId::monospace(code_sz),
            fn_ink,
        );
        let fn_w = fn_g.size().x;
        painter.galley(
            pos2(inner.left() + 1.0_f32, cy - fn_g.size().y * 0.5_f32),
            fn_g,
            fn_ink,
        );

        let sym_x = inner.left() + fn_w + 4.0_f32;
        let sym_w = (sym_right - sym_x).max(8.0_f32);
        let sym_sz = (code_sz - 0.2_f32).max(7.8_f32);
        if rect.width() >= 165.0_f32 && c.changed_symbols.len() > 1 {
            let mut joined = StackKey::<96>::new();
            joined.push_str(&c.changed_symbols[0]);
            joined.push_str(", ");
            joined.push_str(&c.changed_symbols[1]);
            paint_line_left(
                painter,
                sym_x,
                cy,
                sym_w,
                joined.as_str(),
                FontId::monospace(sym_sz),
                p.muted,
                true,
            );
        } else {
            paint_line_left(
                painter,
                sym_x,
                cy,
                sym_w,
                &c.changed_symbols[0],
                FontId::monospace(sym_sz),
                p.muted,
                true,
            );
        }
        body_top += hdr_h + 1.0_f32;
    }

    let body = Rect::from_min_max(pos2(inner.left(), body_top), inner.max);
    let max_lines = ((body.height() / row_pitch).floor() as usize).clamp(2, 4);
    let mut chosen: [Option<&CodeHunkLine>; 4] = [None; 4];
    let n = select_code_excerpt_lines(&c.hunks, max_lines, false, &mut chosen);

    if n > 0 {
        paint_code_excerpt_rows(painter, body, &chosen[..n], code_sz, p, dark);
    } else {
        // Honest fallback when hunks are absent (never pseudorandom stripes).
        let cy = body.center().y;
        let msg = if c.added_lines > 0 && c.removed_lines > 0 {
            format!("+{} \u{2212}{} lines", c.added_lines, c.removed_lines)
        } else if c.added_lines > 0 {
            format!("+{} lines", c.added_lines)
        } else if c.removed_lines > 0 {
            format!("\u{2212}{} lines", c.removed_lines)
        } else {
            "Whitespace / encoding update".to_owned()
        };
        paint_line_left(
            painter,
            body.left() + 2.0_f32,
            cy,
            body.width() - 4.0_f32,
            &msg,
            FontId::monospace(code_sz),
            p.muted,
            true,
        );
    }
}

// ---------------------------------------------------------------------------
// Tier M & L Archetype 4: Metrics / Structured Config / Tabular Card
// ---------------------------------------------------------------------------

fn format_metric_thumb_value(row: &MetricDeltaRow, wide: bool) -> String {
    match (row.numeric_before, row.numeric_after) {
        (Some(b), Some(a)) => format!(
            "{}\u{2192}{}",
            format_compact_number(b),
            format_compact_number(a)
        ),
        (None, Some(a)) => format_compact_number(a),
        (Some(b), None) => format!("\u{2212}{}", format_compact_number(b)),
        (None, None) => {
            let b = row.before.trim();
            let a = row.after.trim();
            if !b.is_empty() && !a.is_empty() {
                if wide {
                    format!(
                        "{}\u{2192}{}",
                        truncate_chars_cow(b, 8),
                        truncate_chars_cow(a, 10)
                    )
                } else {
                    a.to_owned()
                }
            } else if !a.is_empty() {
                a.to_owned()
            } else if !b.is_empty() {
                format!("\u{2212}{b}")
            } else {
                "—".to_owned()
            }
        }
    }
}

fn paint_metric_kv_row(
    painter: &egui::Painter,
    x: f32,
    right_x: f32,
    cy: f32,
    row: &MetricDeltaRow,
    sz: f32,
    p: theme::Palette,
) {
    let total_w = (right_x - x).max(12.0_f32);
    let val_txt = format_metric_thumb_value(row, total_w >= 135.0_f32);
    let tone = metric_row_tone(row, p);
    let val_ink = p.ink_on(tone, p.plinth);
    let val_cap = (total_w * 0.60_f32).max(20.0_f32);
    let val_w = paint_line_right(
        painter,
        right_x,
        cy,
        val_cap,
        &val_txt,
        FontId::new(sz, theme::font_mono_bold()),
        val_ink,
        true,
    );
    let key_avail = (total_w - val_w - 4.0_f32).max(0.0_f32);
    if key_avail >= 12.0_f32 {
        let leaf = short_metric_leaf(&row.key);
        paint_line_left(
            painter,
            x,
            cy,
            key_avail,
            leaf,
            FontId::monospace(sz),
            p.muted,
            true,
        );
    }
}

fn paint_metrics_card(
    painter: &egui::Painter,
    rect: Rect,
    rev: &FileRevision,
    m: &MetricsDeltaData,
    pres: FormatPresentation,
    p: theme::Palette,
) {
    let inner = rect.shrink2(vec2(4.0_f32, 3.5_f32));
    if inner.width() < 14.0_f32 || inner.height() < 12.0_f32 {
        return;
    }

    let accent_ink = p.ink_on(pres.color, p.plinth);
    let text_x = paint_left_accent_bar(painter, inner, accent_ink);
    let content_w = (inner.right() - text_x).max(10.0_f32);

    let sz = if rect.height() >= 64.0_f32 && rect.width() >= 140.0_f32 {
        9.1_f32
    } else if rect.width() >= 96.0_f32 {
        8.5_f32
    } else {
        7.9_f32
    };
    let row_pitch = if rect.height() >= 64.0_f32 {
        13.2_f32
    } else if rect.height() >= 48.0_f32 {
        11.6_f32
    } else {
        10.6_f32
    };

    // Tabular branch (CSV / TSV / JSONL / JSON arrays): row count header + top shifted KPIs.
    if let Some((r0, r1)) = m.row_delta {
        let hdr_h = row_pitch;
        let hdr_cy = inner.top() + hdr_h * 0.5_f32;
        let is_new = rev.previous.is_none() && r0 == 0;
        let (hdr_txt, hdr_tone, suffix) = if is_new {
            let noun = if r1 == 1 { "row" } else { "rows" };
            (format!("{r1} {noun}"), theme::GREEN, None)
        } else if r0 != r1 {
            let tone = if r1 > r0 { theme::GREEN } else { theme::CORAL };
            let delta_s = if r1 > r0 {
                format!("(+{})", r1 - r0)
            } else {
                format!("(\u{2212}{})", r0 - r1)
            };
            (format!("{r0} \u{2192} {r1} rows"), tone, Some(delta_s))
        } else {
            let noun = if r1 == 1 { "row" } else { "rows" };
            let suf = (m.modified_keys > 0).then(|| format!("~{} cols", m.modified_keys));
            (format!("{r1} {noun}"), p.muted, suf)
        };

        let mut hdr_avail = content_w;
        if let Some(ref suf) = suffix {
            if content_w >= 112.0_f32 {
                let sw = paint_line_right(
                    painter,
                    inner.right(),
                    hdr_cy,
                    content_w * 0.40_f32,
                    suf,
                    FontId::monospace((sz - 0.4_f32).max(7.6_f32)),
                    p.muted,
                    true,
                );
                hdr_avail = (content_w - sw - 4.0_f32).max(16.0_f32);
            }
        }
        paint_line_left(
            painter,
            text_x,
            hdr_cy,
            hdr_avail,
            &hdr_txt,
            FontId::new(sz, theme::font_mono_bold()),
            p.ink_on(hdr_tone, p.plinth),
            true,
        );

        let div_y = inner.top() + hdr_h + 1.0_f32;
        painter.line_segment(
            [pos2(text_x, div_y), pos2(inner.right(), div_y)],
            Stroke::new(0.6_f32, p.hairline.gamma_multiply(0.75_f32)),
        );

        let body_top = div_y + 2.0_f32;
        let body_h = (inner.bottom() - body_top).max(0.0_f32);
        let max_kpis = ((body_h / row_pitch).floor() as usize).clamp(1, 3);

        // Pick top shifted numeric KPIs first, then any remaining rows (zero Vec allocation).
        let mut chosen: [Option<&MetricDeltaRow>; 3] = [None; 3];
        let mut picked_idx = [usize::MAX; 3];
        let mut n = 0usize;
        for (idx, row) in m.rows.iter().enumerate() {
            if n >= max_kpis {
                break;
            }
            if row.numeric_before.is_some() || row.numeric_after.is_some() {
                chosen[n] = Some(row);
                picked_idx[n] = idx;
                n += 1;
            }
        }
        if n < max_kpis {
            for (idx, row) in m.rows.iter().enumerate() {
                if n >= max_kpis {
                    break;
                }
                if picked_idx[..n].contains(&idx) {
                    continue;
                }
                chosen[n] = Some(row);
                picked_idx[n] = idx;
                n += 1;
            }
        }

        if n > 0 {
            let pitch = (body_h / n as f32).min(row_pitch + 2.5_f32);
            let pad = ((body_h - pitch * n as f32) * 0.5_f32).max(0.0_f32);
            for (i, row) in chosen[..n].iter().flatten().enumerate() {
                let cy = body_top + pad + (i as f32 + 0.5_f32) * pitch;
                paint_metric_kv_row(painter, text_x, inner.right(), cy, row, sz, p);
            }
        } else if body_h >= 9.0_f32 {
            paint_line_left(
                painter,
                text_x,
                body_top + body_h * 0.5_f32,
                content_w,
                &m.format_label,
                FontId::proportional(sz),
                p.muted,
                false,
            );
        }
        return;
    }

    // Structured config / JSON / YAML / TOML / XML / Report: 2-4 prioritized `key  val` rows.
    let max_rows = ((inner.height() / row_pitch).floor() as usize).clamp(2, 4);
    let count = m.rows.len().min(max_rows);
    if count > 0 {
        let pitch = (inner.height() / count as f32).min(row_pitch + 2.5_f32);
        let pad = ((inner.height() - pitch * count as f32) * 0.5_f32).max(0.0_f32);
        for (i, row) in m.rows.iter().take(count).enumerate() {
            let cy = inner.top() + pad + (i as f32 + 0.5_f32) * pitch;
            paint_metric_kv_row(painter, text_x, inner.right(), cy, row, sz, p);
        }
        return;
    }

    // Fallback when structured file has zero diff rows: show only non-zero key counts.
    let cy = inner.center().y;
    let mut x = text_x;
    let mut painted_any = false;
    let counts = [
        ("+", m.added_keys, theme::GREEN),
        ("~", m.modified_keys, p.amber),
        ("\u{2212}", m.removed_keys, theme::CORAL),
    ];
    for (sym, cnt, tone) in counts {
        if cnt > 0 && x < inner.right() - 10.0_f32 {
            let txt = format!("{sym}{cnt}");
            let w = paint_line_left(
                painter,
                x,
                cy,
                inner.right() - x,
                &txt,
                FontId::new(sz, theme::font_mono_bold()),
                p.ink_on(tone, p.plinth),
                true,
            );
            x += w + 6.0_f32;
            painted_any = true;
        }
    }
    if !painted_any {
        paint_line_left(
            painter,
            text_x,
            cy,
            content_w,
            &m.format_label,
            FontId::monospace(sz),
            p.muted,
            true,
        );
    }
}

// ---------------------------------------------------------------------------
// Tier M & L Archetype 5: RichPreview (HTML Chrome / Package / PDF Fallback)
// ---------------------------------------------------------------------------

fn extract_pdf_page_count(detail: &str, headline: &str) -> Option<u32> {
    for src in [detail, headline] {
        for part in src.split('·') {
            let t = part.trim();
            if let Some(num) = t
                .strip_suffix(" pages")
                .or_else(|| t.strip_suffix(" page"))
            {
                if let Ok(n) = num.trim().parse::<u32>() {
                    if n > 0 {
                        return Some(n);
                    }
                }
            }
        }
    }
    None
}

fn is_html_boilerplate_line(trimmed: &str) -> bool {
    let bytes = trimmed.as_bytes();
    if bytes.is_empty() || bytes[0] != b'<' {
        return false;
    }
    const BOILERPLATE: &[&str] = &[
        "<!doctype",
        "<html",
        "</html",
        "<head",
        "</head",
        "<meta",
        "<link",
        "<body",
        "</body",
        "<div",
        "</div",
        "<style",
        "</style",
        "<script",
        "</script",
        "<!--",
        "-->",
    ];
    BOILERPLATE.iter().any(|prefix| {
        trimmed.len() >= prefix.len()
            && trimmed.is_char_boundary(prefix.len())
            && trimmed[..prefix.len()].eq_ignore_ascii_case(prefix)
    })
}

fn find_ascii_ci(haystack: &str, needle: &str) -> Option<usize> {
    let hb = haystack.as_bytes();
    let nb = needle.as_bytes();
    if nb.is_empty() || nb.len() > hb.len() {
        return None;
    }
    let first = nb[0].to_ascii_lowercase();
    let limit = hb.len() - nb.len();
    let mut i = 0usize;
    while i <= limit {
        if hb[i].to_ascii_lowercase() == first && hb[i..i + nb.len()].eq_ignore_ascii_case(nb) {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_html_tag_inner<'a>(html: &'a str, open_prefix: &str, close_tag: &str) -> Option<&'a str> {
    let mut offset = 0usize;
    while offset < html.len() {
        let rel = find_ascii_ci(&html[offset..], open_prefix)?;
        let tag_start = offset + rel;
        let after_name = tag_start + open_prefix.len();
        let next_b = html.as_bytes().get(after_name).copied();
        if !matches!(next_b, Some(b'>' | b' ' | b'\t' | b'\r' | b'\n')) {
            offset = after_name;
            continue;
        }
        let open_end_rel = html[after_name..].find('>')?;
        let open_attrs = &html[after_name..after_name + open_end_rel];
        let inner_start = after_name + open_end_rel + 1;
        if open_attrs.trim_end().ends_with('/') {
            offset = inner_start;
            continue;
        }
        let close_rel = find_ascii_ci(&html[inner_start..], close_tag)?;
        return Some(&html[inner_start..inner_start + close_rel]);
    }
    None
}

fn clean_html_text(raw: &str, max_chars: usize) -> Option<String> {
    let mut out = String::with_capacity(raw.len().min(max_chars));
    let mut in_tag = false;
    let mut prev_space = true;
    let mut chars_out = 0usize;
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() && chars_out < max_chars {
        let rest = &raw[i..];
        let Some(ch) = rest.chars().next() else {
            break;
        };
        if ch == '<' {
            in_tag = true;
            i += 1;
            continue;
        }
        if in_tag {
            if ch == '>' {
                in_tag = false;
            }
            i += ch.len_utf8();
            continue;
        }
        if ch == '&' {
            if let Some(semi) = rest.as_bytes()[..rest.len().min(10)]
                .iter()
                .position(|&b| b == b';')
            {
                let entity = &rest[..=semi];
                let decoded = match entity {
                    "&amp;" => Some('&'),
                    "&lt;" => Some('<'),
                    "&gt;" => Some('>'),
                    "&quot;" => Some('"'),
                    "&#39;" | "&apos;" => Some('\''),
                    "&nbsp;" => Some(' '),
                    "&mdash;" => Some('—'),
                    "&ndash;" => Some('–'),
                    _ => None,
                };
                if let Some(dch) = decoded {
                    if dch.is_whitespace() {
                        if !prev_space {
                            out.push(' ');
                            chars_out += 1;
                            prev_space = true;
                        }
                    } else {
                        out.push(dch);
                        chars_out += 1;
                        prev_space = false;
                    }
                    i += semi + 1;
                    continue;
                }
            }
        }
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                chars_out += 1;
                prev_space = true;
            }
        } else {
            out.push(ch);
            chars_out += 1;
            prev_space = false;
        }
        i += ch.len_utf8();
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        None
    } else if trimmed.len() == out.len() {
        Some(out)
    } else {
        Some(trimmed.to_owned())
    }
}

fn utf8_prefix_lossless(bytes: &[u8], max_bytes: usize) -> Option<&str> {
    let mut end = bytes.len().min(max_bytes);
    while end > 0 {
        if let Ok(s) = std::str::from_utf8(&bytes[..end]) {
            return Some(s);
        }
        if bytes.len().min(max_bytes) - end >= 3 {
            break;
        }
        end -= 1;
    }
    None
}

fn extract_html_title_and_h1(r: &RichPreviewDeltaData) -> (Option<String>, Option<String>) {
    let mut title = None;
    let mut h1 = None;
    if let PreviewBytes::Inline(bytes) = &r.preview.after {
        if let Some(head) = utf8_prefix_lossless(bytes, 12_288) {
            title = find_html_tag_inner(head, "<title", "</title").and_then(|s| clean_html_text(s, 72));
            h1 = find_html_tag_inner(head, "<h1", "</h1").and_then(|s| clean_html_text(s, 72));
        }
    }
    if title.is_none() && h1.is_none() {
        if let Some(c) = &r.secondary_hunks {
            for line in &c.hunks {
                if title.is_none() {
                    title = find_html_tag_inner(&line.text, "<title", "</title")
                        .and_then(|s| clean_html_text(s, 72));
                }
                if h1.is_none() {
                    h1 = find_html_tag_inner(&line.text, "<h1", "</h1")
                        .and_then(|s| clean_html_text(s, 72));
                }
                if title.is_some() && h1.is_some() {
                    break;
                }
            }
        }
    }
    (title, h1)
}

fn is_low_signal_package_part(path: &str) -> bool {
    path.eq_ignore_ascii_case("[Content_Types].xml")
        || path.starts_with("_rels/")
        || path.contains("/_rels/")
        || path.ends_with(".rels")
        || path.eq_ignore_ascii_case("mimetype")
        || path.starts_with("META-INF/")
}

#[allow(clippy::too_many_arguments)]
fn paint_rich_preview_card(
    painter: &egui::Painter,
    rect: Rect,
    rev: &FileRevision,
    r: &RichPreviewDeltaData,
    headline: &str,
    p: theme::Palette,
    dark: bool,
    show_corner_stat: bool,
) {
    let pres = r.preview.probe.presentation;
    let is_html = r.preview.probe.format_id.eq_ignore_ascii_case("html")
        || matches!(r.preview.probe.ext.as_str(), "html" | "htm");

    if is_html {
        paint_html_preview_card(painter, rect, rev, r, headline, p, dark);
        return;
    }

    if let Some(c) = &r.secondary_hunks {
        paint_code_excerpt_card(painter, rect, c, p, dark, show_corner_stat);
        return;
    }

    if let Some(a) = &r.secondary_archive {
        paint_rich_package_card(painter, rect, rev, r, a, headline, p);
        return;
    }

    // Remaining RichPreview (PDF fallback if pdftoppm unavailable, Audio, 3D, Fonts, etc.):
    // purposeful metadata + size / digest card (never a blank box repeating the format tag).
    let inner = rect.shrink2(vec2(4.0_f32, 3.5_f32));
    if inner.width() < 12.0_f32 || inner.height() < 12.0_f32 {
        return;
    }
    let accent_ink = p.ink_on(pres.color, p.plinth);
    let text_x = paint_left_accent_bar(painter, inner, accent_ink);
    let content_w = (inner.right() - text_x).max(8.0_f32);
    let sz = if rect.width() >= 110.0_f32 && rect.height() >= 54.0_f32 {
        9.0_f32
    } else if rect.width() >= 86.0_f32 {
        8.5_f32
    } else {
        8.0_f32
    };

    let primary = if !r.detail.trim().is_empty() {
        r.detail.trim()
    } else if !headline.trim().is_empty() {
        headline.trim()
    } else {
        pres.display_name
    };

    let row_pitch = if rect.height() >= 54.0_f32 {
        13.0_f32
    } else {
        11.2_f32
    };
    let rows = ((inner.height() / row_pitch).floor() as usize).clamp(2, 3);
    let pitch = (inner.height() / rows as f32).min(row_pitch + 3.0_f32);
    let top_pad = ((inner.height() - pitch * rows as f32) * 0.5_f32).max(0.0_f32);

    // Row 1: real detail / page count / headline.
    let cy0 = inner.top() + top_pad + 0.5_f32 * pitch;
    paint_line_left(
        painter,
        text_x,
        cy0,
        content_w,
        primary,
        FontId::new(sz, theme::font_medium()),
        p.text,
        false,
    );

    // Row 2: size transition or tinted delta.
    let cy1 = inner.top() + top_pad + 1.5_f32 * pitch;
    paint_size_transition_line(painter, text_x, inner.right(), cy1, rev, sz - 0.2_f32, p);

    // Row 3 (when tall enough): short hash transition.
    if rows >= 3 {
        let cy2 = inner.top() + top_pad + 2.5_f32 * pitch;
        paint_digest_transition_line(painter, text_x, content_w, cy2, rev, sz - 0.4_f32, p);
    }
}

fn paint_html_preview_card(
    painter: &egui::Painter,
    rect: Rect,
    rev: &FileRevision,
    r: &RichPreviewDeltaData,
    headline: &str,
    p: theme::Palette,
    dark: bool,
) {
    let inset_r = rect.shrink(0.8_f32);
    if inset_r.width() < 16.0_f32 || inset_r.height() < 18.0_f32 {
        return;
    }

    // Sleek 7px micro-chrome browser strip along the top edge.
    let chrome_h = 7.0_f32;
    let chrome_r = Rect::from_min_size(inset_r.min, vec2(inset_r.width(), chrome_h));
    let chrome_bg = p
        .plinth
        .lerp_to_gamma(p.header, if dark { 0.72_f32 } else { 0.85_f32 });
    painter.rect_filled(
        chrome_r,
        CornerRadius {
            nw: 3,
            ne: 3,
            sw: 0,
            se: 0,
        },
        chrome_bg,
    );
    painter.line_segment(
        [
            pos2(chrome_r.left(), chrome_r.bottom()),
            pos2(chrome_r.right(), chrome_r.bottom()),
        ],
        Stroke::new(0.6_f32, p.hairline),
    );

    let dot_y = chrome_r.center().y;
    let dot_col = p.muted.gamma_multiply(if dark { 0.50_f32 } else { 0.45_f32 });
    for idx in 0..3_usize {
        painter.circle_filled(
            pos2(chrome_r.left() + 5.0_f32 + idx as f32 * 4.2_f32, dot_y),
            1.15_f32,
            dot_col,
        );
    }
    if chrome_r.width() >= 120.0_f32 {
        let bar_x = chrome_r.left() + 20.0_f32;
        let bar_w = (chrome_r.width() * 0.42_f32).min(96.0_f32);
        let addr_r = Rect::from_min_size(pos2(bar_x, dot_y - 1.5_f32), vec2(bar_w, 3.0_f32));
        painter.rect_filled(
            addr_r,
            CornerRadius::same(1),
            p.hairline.gamma_multiply(if dark { 0.65_f32 } else { 0.80_f32 }),
        );
    }

    let body = Rect::from_min_max(
        pos2(inset_r.left() + 3.5_f32, chrome_r.bottom() + 2.5_f32),
        pos2(inset_r.right() - 3.5_f32, inset_r.bottom() - 2.5_f32),
    );
    if body.width() < 10.0_f32 || body.height() < 10.0_f32 {
        return;
    }

    let title_sz = if rect.width() >= 115.0_f32 && rect.height() >= 52.0_f32 {
        9.4_f32
    } else if rect.width() >= 86.0_f32 {
        8.6_f32
    } else {
        8.1_f32
    };
    let code_sz = (title_sz - 0.5_f32).max(7.8_f32);
    let (title, h1) = extract_html_title_and_h1(r);
    let heading = title.as_deref().or(h1.as_deref());

    let mut cur_top = body.top();
    if let Some(heading_txt) = heading {
        let hdr_h = (title_sz + 3.0_f32).min(body.height());
        paint_line_left(
            painter,
            body.left() + 1.0_f32,
            cur_top + hdr_h * 0.5_f32,
            body.width() - 2.0_f32,
            heading_txt,
            FontId::new(title_sz, theme::font_semibold()),
            p.text,
            false,
        );
        cur_top += hdr_h + 1.5_f32;
    }

    let rem_rect = Rect::from_min_max(pos2(body.left(), cur_top), body.max);
    if rem_rect.height() >= 10.0_f32 {
        if let Some(c) = &r.secondary_hunks {
            let max_lines = ((rem_rect.height() / (code_sz + 2.8_f32)).floor() as usize).clamp(1, 3);
            let mut chosen: [Option<&CodeHunkLine>; 4] = [None; 4];
            let n = select_code_excerpt_lines(&c.hunks, max_lines, true, &mut chosen);
            if n > 0 {
                paint_code_excerpt_rows(painter, rem_rect, &chosen[..n], code_sz, p, dark);
                return;
            }
        }
        // Secondary subtitle if we had both `<title>` and a distinct `<h1>`.
        if let (Some(t), Some(h)) = (title.as_deref(), h1.as_deref()) {
            if !t.eq_ignore_ascii_case(h) {
                paint_line_left(
                    painter,
                    rem_rect.left() + 1.0_f32,
                    rem_rect.top() + rem_rect.height() * 0.5_f32,
                    rem_rect.width() - 2.0_f32,
                    h,
                    FontId::proportional(code_sz),
                    p.muted,
                    false,
                );
                return;
            }
        }
        let fallback = if !headline.trim().is_empty() {
            headline.trim()
        } else if !r.detail.trim().is_empty() {
            r.detail.trim()
        } else {
            rev.short_name()
        };
        paint_line_left(
            painter,
            rem_rect.left() + 1.0_f32,
            rem_rect.top() + rem_rect.height() * 0.5_f32,
            rem_rect.width() - 2.0_f32,
            fallback,
            FontId::proportional(code_sz),
            p.muted,
            false,
        );
    }
}

fn paint_rich_package_card(
    painter: &egui::Painter,
    rect: Rect,
    rev: &FileRevision,
    r: &RichPreviewDeltaData,
    a: &ArchiveDeltaData,
    headline: &str,
    p: theme::Palette,
) {
    let inner = rect.shrink2(vec2(4.0_f32, 3.5_f32));
    if inner.width() < 14.0_f32 || inner.height() < 12.0_f32 {
        return;
    }

    let pres = r.preview.probe.presentation;
    let text_x = paint_left_accent_bar(painter, inner, p.ink_on(pres.color, p.plinth));
    let content_w = (inner.right() - text_x).max(8.0_f32);

    let sz = if rect.height() >= 60.0_f32 && rect.width() >= 130.0_f32 {
        9.0_f32
    } else if rect.width() >= 92.0_f32 {
        8.4_f32
    } else {
        7.9_f32
    };
    let row_pitch = if rect.height() >= 60.0_f32 {
        13.0_f32
    } else {
        11.0_f32
    };

    // Top summary row: `headline` / `r.detail`.
    let hdr_h = row_pitch;
    let hdr_txt = if !headline.trim().is_empty() {
        headline.trim()
    } else if !r.detail.trim().is_empty() {
        r.detail.trim()
    } else {
        pres.display_name
    };
    paint_line_left(
        painter,
        text_x,
        inner.top() + hdr_h * 0.5_f32,
        content_w,
        hdr_txt,
        FontId::new(sz, theme::font_medium()),
        p.text,
        false,
    );

    let div_y = inner.top() + hdr_h + 1.0_f32;
    painter.line_segment(
        [pos2(text_x, div_y), pos2(inner.right(), div_y)],
        Stroke::new(0.6_f32, p.hairline.gamma_multiply(0.70_f32)),
    );

    let list_top = div_y + 2.0_f32;
    let list_h = (inner.bottom() - list_top).max(0.0_f32);
    let max_items = ((list_h / row_pitch).floor() as usize).clamp(1, 3);

    // Prioritize meaningful document parts over Office/EPUB boilerplate manifests.
    let mut items: [(&str, Color32, &str); 3] = [("", Color32::TRANSPARENT, ""); 3];
    let mut count = 0usize;
    let groups: [(&str, Color32, &[String]); 3] = [
        ("~", p.amber, a.modified.as_slice()),
        ("+", theme::GREEN, a.added.as_slice()),
        ("\u{2212}", theme::CORAL, a.removed.as_slice()),
    ];
    for &(sym, tone, entries) in &groups {
        for entry in entries {
            if count >= max_items {
                break;
            }
            if is_low_signal_package_part(entry) {
                continue;
            }
            items[count] = (sym, tone, entry.as_str());
            count += 1;
        }
    }
    if count == 0 {
        for &(sym, tone, entries) in &groups {
            for entry in entries {
                if count >= max_items {
                    break;
                }
                items[count] = (sym, tone, entry.as_str());
                count += 1;
            }
        }
    }

    if count == 0 {
        paint_size_transition_line(
            painter,
            text_x,
            inner.right(),
            list_top + list_h * 0.5_f32,
            rev,
            sz - 0.2_f32,
            p,
        );
        return;
    }

    let pitch = (list_h / count as f32).min(row_pitch + 2.0_f32);
    let pad = ((list_h - pitch * count as f32) * 0.5_f32).max(0.0_f32);
    let sym_w = 8.0_f32;
    for (i, &(sym, tone, path)) in items[..count].iter().enumerate() {
        let cy = list_top + pad + (i as f32 + 0.5_f32) * pitch;
        let sym_ink = p.ink_on(tone, p.plinth);
        let sg = painter.layout_no_wrap(
            sym.to_owned(),
            FontId::new(sz - 0.2_f32, theme::font_mono_bold()),
            sym_ink,
        );
        painter.galley(pos2(text_x, cy - sg.size().y * 0.5_f32), sg, sym_ink);
        let display = if content_w >= 135.0_f32 {
            path
        } else {
            short_path_leaf(path)
        };
        paint_line_left(
            painter,
            text_x + sym_w,
            cy,
            (content_w - sym_w).max(6.0_f32),
            display,
            FontId::monospace((sz - 0.2_f32).max(7.6_f32)),
            p.muted,
            true,
        );
    }
}

// ---------------------------------------------------------------------------
// Tier M & L Archetype 6: Archive Manifest Excerpt Card
// ---------------------------------------------------------------------------

fn paint_archive_manifest_card(
    painter: &egui::Painter,
    rect: Rect,
    rev: &FileRevision,
    a: &ArchiveDeltaData,
    p: theme::Palette,
) {
    let inner = rect.shrink2(vec2(4.0_f32, 3.5_f32));
    if inner.width() < 14.0_f32 || inner.height() < 12.0_f32 {
        return;
    }

    let pres = rev_format_presentation(rev);
    let text_x = paint_left_accent_bar(painter, inner, p.ink_on(pres.color, p.plinth));
    let content_w = (inner.right() - text_x).max(10.0_f32);

    let sz = if rect.height() >= 64.0_f32 && rect.width() >= 140.0_f32 {
        9.0_f32
    } else if rect.width() >= 96.0_f32 {
        8.5_f32
    } else {
        7.9_f32
    };
    let row_pitch = if rect.height() >= 64.0_f32 {
        13.0_f32
    } else if rect.height() >= 48.0_f32 {
        11.4_f32
    } else {
        10.4_f32
    };

    let n_add = a.added.len();
    let n_mod = a.modified.len();
    let n_del = a.removed.len();
    let total_changed = n_add.saturating_add(n_mod).saturating_add(n_del);
    let is_new = rev.previous.is_none();

    let hdr_h = row_pitch;
    let hdr_cy = inner.top() + hdr_h * 0.5_f32;
    let div_y = inner.top() + hdr_h + 1.0_f32;
    let list_top = div_y + 2.0_f32;
    let list_h = (inner.bottom() - list_top).max(0.0_f32);
    let max_list_rows = ((list_h / row_pitch).floor() as usize).clamp(1, 4);

    // Reserve a dedicated "+N more" row when height fits >= 3 list rows; otherwise tuck it on header right.
    let (file_slots, inline_more_on_hdr) = if total_changed > max_list_rows {
        if max_list_rows >= 3 {
            (max_list_rows - 1, false)
        } else {
            (max_list_rows, true)
        }
    } else {
        (max_list_rows, false)
    };
    let hidden_count = total_changed.saturating_sub(file_slots);

    // Row 1: Compact tally showing ONLY non-zero counts (`7 files` or `+2 ~1`, NO `~0 −0`).
    let mut hdr_right = inner.right();
    if inline_more_on_hdr && hidden_count > 0 && content_w >= 104.0_f32 {
        let more_txt = format!("+{hidden_count} more");
        let mw = paint_line_right(
            painter,
            hdr_right,
            hdr_cy,
            content_w * 0.45_f32,
            &more_txt,
            FontId::monospace((sz - 0.4_f32).max(7.6_f32)),
            p.muted,
            true,
        );
        hdr_right -= mw + 5.0_f32;
    }

    if is_new && n_add > 0 {
        let noun = if n_add == 1 { "file" } else { "files" };
        let txt = format!("{n_add} {noun}");
        paint_line_left(
            painter,
            text_x,
            hdr_cy,
            (hdr_right - text_x).max(8.0_f32),
            &txt,
            FontId::new(sz, theme::font_mono_bold()),
            p.ink_on(theme::GREEN, p.plinth),
            true,
        );
    } else if total_changed > 0 {
        let mut cx = text_x;
        let segments = [
            ("+", n_add, theme::GREEN),
            ("~", n_mod, p.amber),
            ("\u{2212}", n_del, theme::CORAL),
        ];
        for (sym, cnt, tone) in segments {
            if cnt == 0 || cx >= hdr_right - 8.0_f32 {
                continue;
            }
            let txt = format!("{sym}{cnt}");
            let w = paint_line_left(
                painter,
                cx,
                hdr_cy,
                hdr_right - cx,
                &txt,
                FontId::new(sz, theme::font_mono_bold()),
                p.ink_on(tone, p.plinth),
                true,
            );
            cx += w + 5.0_f32;
        }
    } else {
        let noun = if a.unchanged == 1 { "file" } else { "files" };
        let txt = format!("{} unchanged {noun}", a.unchanged);
        paint_line_left(
            painter,
            text_x,
            hdr_cy,
            (hdr_right - text_x).max(8.0_f32),
            &txt,
            FontId::monospace(sz),
            p.muted,
            true,
        );
    }

    painter.line_segment(
        [pos2(text_x, div_y), pos2(inner.right(), div_y)],
        Stroke::new(0.6_f32, p.hairline.gamma_multiply(0.75_f32)),
    );

    if total_changed == 0 || list_h < 8.0_f32 {
        return;
    }

    // Collect up to 3 real changed member filenames without Vec allocation.
    let mut entries: [(&str, Color32, &str); 4] = [("", Color32::TRANSPARENT, ""); 4];
    let mut count = 0usize;
    let cap = file_slots.min(4);
    for s in &a.modified {
        if count >= cap {
            break;
        }
        entries[count] = ("~", p.amber, s.as_str());
        count += 1;
    }
    for s in &a.added {
        if count >= cap {
            break;
        }
        entries[count] = ("+", theme::GREEN, s.as_str());
        count += 1;
    }
    for s in &a.removed {
        if count >= cap {
            break;
        }
        entries[count] = ("\u{2212}", theme::CORAL, s.as_str());
        count += 1;
    }

    let show_more_row = !inline_more_on_hdr && hidden_count > 0;
    let total_rows = count + usize::from(show_more_row);
    if total_rows == 0 {
        return;
    }

    let pitch = (list_h / total_rows as f32).min(row_pitch + 2.0_f32);
    let top_pad = ((list_h - pitch * total_rows as f32) * 0.5_f32).max(0.0_f32);
    let sym_w = if sz >= 8.8_f32 { 8.5_f32 } else { 7.5_f32 };

    for (i, &(sym, tone, path)) in entries[..count].iter().enumerate() {
        let cy = list_top + top_pad + (i as f32 + 0.5_f32) * pitch;
        let sym_ink = p.ink_on(tone, p.plinth);
        let sg = painter.layout_no_wrap(
            sym.to_owned(),
            FontId::new(sz, theme::font_mono_bold()),
            sym_ink,
        );
        painter.galley(pos2(text_x, cy - sg.size().y * 0.5_f32), sg, sym_ink);
        let name = short_path_leaf(path);
        let name_col = if sym == "\u{2212}" { p.muted } else { p.text };
        paint_line_left(
            painter,
            text_x + sym_w,
            cy,
            (content_w - sym_w).max(6.0_f32),
            name,
            FontId::monospace((sz - 0.1_f32).max(7.6_f32)),
            name_col,
            true,
        );
    }

    if show_more_row {
        let cy = list_top + top_pad + (count as f32 + 0.5_f32) * pitch;
        let more_txt = format!("+{hidden_count} more");
        paint_line_left(
            painter,
            text_x + sym_w,
            cy,
            (content_w - sym_w).max(6.0_f32),
            &more_txt,
            FontId::monospace((sz - 0.3_f32).max(7.6_f32)),
            p.muted,
            true,
        );
    }
}

// ---------------------------------------------------------------------------
// Tier M & L Archetype 7: Binary / Opaque Fingerprint Card
// ---------------------------------------------------------------------------

fn short_digest(digest: &str) -> &str {
    let hex = digest.rsplit_once(':').map_or(digest, |(_, h)| h).trim();
    match hex.char_indices().nth(4) {
        Some((idx, _)) => &hex[..idx],
        None => hex,
    }
}

fn paint_size_transition_line(
    painter: &egui::Painter,
    x: f32,
    right_x: f32,
    cy: f32,
    rev: &FileRevision,
    sz: f32,
    p: theme::Palette,
) {
    let avail_w = (right_x - x).max(10.0_f32);
    let prev_b = rev.previous.as_ref().and_then(|s| s.bytes);
    let curr_b = rev.current.bytes;

    match (prev_b, curr_b) {
        (Some(b0), Some(b1)) => {
            let delta = i64::try_from(b1)
                .ok()
                .zip(i64::try_from(b0).ok())
                .and_then(|(c, pr)| c.checked_sub(pr));
            let delta_tone = match delta {
                Some(d) if d > 0 => theme::GREEN,
                Some(d) if d < 0 => theme::CORAL,
                _ => p.muted,
            };
            if avail_w >= 140.0_f32 {
                let mut left_cap = avail_w;
                if let Some(d) = delta {
                    let ds = format_byte_delta(d);
                    let dw = paint_line_right(
                        painter,
                        right_x,
                        cy,
                        avail_w * 0.40_f32,
                        &ds,
                        FontId::new(sz, theme::font_mono_bold()),
                        p.ink_on(delta_tone, p.plinth),
                        true,
                    );
                    left_cap = (avail_w - dw - 5.0_f32).max(16.0_f32);
                }
                let span = format!("{} \u{2192} {}", format_byte_size(b0), format_byte_size(b1));
                paint_line_left(
                    painter,
                    x,
                    cy,
                    left_cap,
                    &span,
                    FontId::monospace(sz),
                    p.text,
                    true,
                );
            } else if avail_w >= 88.0_f32 {
                let span = format!("{} \u{2192} {}", format_byte_size(b0), format_byte_size(b1));
                paint_line_left(
                    painter,
                    x,
                    cy,
                    avail_w,
                    &span,
                    FontId::monospace(sz),
                    p.text,
                    true,
                );
            } else if let Some(d) = delta {
                let ds = format_byte_delta(d);
                paint_line_left(
                    painter,
                    x,
                    cy,
                    avail_w,
                    &ds,
                    FontId::new(sz, theme::font_mono_bold()),
                    p.ink_on(delta_tone, p.plinth),
                    true,
                );
            } else {
                let sz_txt = format_byte_size(b1);
                paint_line_left(
                    painter,
                    x,
                    cy,
                    avail_w,
                    &sz_txt,
                    FontId::monospace(sz),
                    p.text,
                    true,
                );
            }
        }
        (None, Some(b1)) => {
            let sz_txt = format_byte_size(b1);
            let mut left_cap = avail_w;
            if avail_w >= 92.0_f32 {
                let nw = paint_line_right(
                    painter,
                    right_x,
                    cy,
                    36.0_f32,
                    "NEW",
                    FontId::new((sz - 0.3_f32).max(7.6_f32), theme::font_mono_bold()),
                    p.ink_on(theme::GREEN, p.plinth),
                    true,
                );
                left_cap = (avail_w - nw - 4.0_f32).max(16.0_f32);
            }
            paint_line_left(
                painter,
                x,
                cy,
                left_cap,
                &sz_txt,
                FontId::new(sz, theme::font_mono_bold()),
                p.text,
                true,
            );
        }
        _ => {
            let badge = rev.rev_badge();
            paint_line_left(
                painter,
                x,
                cy,
                avail_w,
                &badge,
                FontId::monospace(sz),
                p.muted,
                true,
            );
        }
    }
}

fn paint_digest_transition_line(
    painter: &egui::Painter,
    x: f32,
    max_w: f32,
    cy: f32,
    rev: &FileRevision,
    sz: f32,
    p: theme::Palette,
) {
    let curr_h = short_digest(&rev.current.blob_digest);
    let prev_h = rev
        .previous
        .as_ref()
        .map(|s| short_digest(&s.blob_digest))
        .filter(|h| !h.is_empty());

    let txt = match (prev_h, !curr_h.is_empty()) {
        (Some(ph), true) if ph == curr_h => format!("#{curr_h} (same)"),
        (Some(ph), true) => format!("{ph} \u{2192} {curr_h}"),
        (None, true) => format!("#{curr_h}"),
        _ => return,
    };
    paint_line_left(
        painter,
        x,
        cy,
        max_w,
        &txt,
        FontId::monospace(sz),
        p.muted,
        true,
    );
}

fn paint_binary_fingerprint_card(
    painter: &egui::Painter,
    rect: Rect,
    rev: &FileRevision,
    detail: Option<&str>,
    p: theme::Palette,
) {
    let inner = rect.shrink2(vec2(4.0_f32, 3.5_f32));
    if inner.width() < 12.0_f32 || inner.height() < 12.0_f32 {
        return;
    }

    let pres = rev_format_presentation(rev);
    let text_x = paint_left_accent_bar(painter, inner, p.ink_on(pres.color, p.plinth));
    let content_w = (inner.right() - text_x).max(8.0_f32);

    let sz = if rect.height() >= 60.0_f32 && rect.width() >= 130.0_f32 {
        9.0_f32
    } else if rect.width() >= 90.0_f32 {
        8.4_f32
    } else {
        7.9_f32
    };
    let row_pitch = if rect.height() >= 60.0_f32 {
        13.2_f32
    } else {
        11.2_f32
    };

    let has_third = inner.height() >= row_pitch * 2.8_f32;
    let rows = if has_third { 3usize } else { 2usize };
    let pitch = (inner.height() / rows as f32).min(row_pitch + 3.0_f32);
    let top_pad = ((inner.height() - pitch * rows as f32) * 0.5_f32).max(0.0_f32);

    // Row 1: `14.2 KB → 18.6 KB` + tinted `+4.4 KB` (or compact delta when narrow).
    let cy0 = inner.top() + top_pad + 0.5_f32 * pitch;
    paint_size_transition_line(painter, text_x, inner.right(), cy0, rev, sz, p);

    // Row 2: short hash transition (`a9f2 → c41d`) — or tinted delta when mid-width + hash on row 3.
    let cy1 = inner.top() + top_pad + 1.5_f32 * pitch;
    let need_delta_row = has_third
        && content_w >= 88.0_f32
        && content_w < 140.0_f32
        && rev.previous.is_some()
        && rev.byte_delta().is_some();

    if need_delta_row {
        if let Some(bd) = rev.byte_delta() {
            let tone = if bd > 0 {
                theme::GREEN
            } else if bd < 0 {
                theme::CORAL
            } else {
                p.muted
            };
            let ds = format_byte_delta(bd);
            paint_line_left(
                painter,
                text_x,
                cy1,
                content_w,
                &ds,
                FontId::new(sz - 0.2_f32, theme::font_mono_bold()),
                p.ink_on(tone, p.plinth),
                true,
            );
        }
        let cy2 = inner.top() + top_pad + 2.5_f32 * pitch;
        paint_digest_transition_line(painter, text_x, content_w, cy2, rev, sz - 0.3_f32, p);
    } else {
        paint_digest_transition_line(painter, text_x, content_w, cy1, rev, sz - 0.2_f32, p);
        if has_third {
            let cy2 = inner.top() + top_pad + 2.5_f32 * pitch;
            let footer = detail
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(pres.display_name);
            paint_line_left(
                painter,
                text_x,
                cy2,
                content_w,
                footer,
                FontId::proportional((sz - 0.3_f32).max(7.6_f32)),
                p.muted,
                false,
            );
        }
    }
}
