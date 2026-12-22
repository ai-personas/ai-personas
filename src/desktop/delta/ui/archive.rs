//! Archive manifest diff, Code symbol/hunk pane, and SummaryOnly / Loading fallback bodies.

use super::hunks::{hunk_highlight_mode_for_rev, paint_virtualized_hunks};
use super::primitives::{
    contains_ascii_ci, format_byte_delta, paint_calm_filter_notice, paint_calm_notice,
    paint_micro_inline_pill,
};
use super::super::{ArchiveDeltaData, CodeDeltaData, DeltaResult, FileRevision};
use super::thumbs::paint_monogram_mini_thumb;
use super::{ArchiveVirtualRow, FilterCacheKind, FilteredListCache};
use crate::desktop::{design, theme};
use eframe::egui::{
    self, pos2, vec2, Align, Color32, CornerRadius, FontId, Margin, Rect, RichText, Sense, Shape,
    Stroke, StrokeKind, TextStyle, TextWrapMode, Ui, WidgetText,
};

const ROW_H_ARCHIVE: f32 = 22.0_f32;
const ARCHIVE_BOTTOM_CLEARANCE: f32 = 28.0_f32;

// ---------------------------------------------------------------------------
// Code Diff (Symbol Pills + Virtualized Syntax-Tinted Hunks)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_code_inspector_body(
    ui: &mut Ui,
    rev: &FileRevision,
    c: &CodeDeltaData,
    filter: &mut String,
    cache: &mut FilteredListCache,
    body_h: f32,
    compact: bool,
    p: theme::Palette,
    dark: bool,
) {
    let body_bottom = ui.cursor().min.y + body_h;
    if !c.changed_symbols.is_empty() {
        let strip_h = 22.0_f32;
        ui.allocate_ui_with_layout(
            vec2(ui.available_width().max(120.0_f32), strip_h),
            egui::Layout::left_to_right(Align::Center),
            |ui| {
                egui::ScrollArea::horizontal()
                    .id_salt(("delta-code-syms", rev.id))
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0_f32;
                        for sym in c.changed_symbols.iter().take(16) {
                            paint_micro_inline_pill(ui, sym, p.blue, true, p);
                        }
                    });
            },
        );
    }

    let trunc_h = if c.truncated { 20.0_f32 } else { 0.0_f32 };
    let diff_h = (body_bottom - ui.cursor().min.y - trunc_h).max(80.0_f32);
    let hl_mode = hunk_highlight_mode_for_rev(rev, None);
    paint_virtualized_hunks(
        ui,
        ("delta-code-hunks", rev.id),
        rev.id,
        FilterCacheKind::Code,
        &c.hunks,
        hl_mode,
        filter,
        cache,
        diff_h,
        compact,
        p,
        dark,
    );

    if c.truncated {
        ui.label(
            design::italic(
                "Diff truncated to preview budget · full file retained in workspace",
                10.5_f32,
            )
            .color(p.muted),
        );
    }
}

// ---------------------------------------------------------------------------
// Archive Diff (Virtualized Added / Modified / Removed Rows)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_archive_inspector_body(
    ui: &mut Ui,
    rev: &FileRevision,
    a: &ArchiveDeltaData,
    filter: &mut String,
    cache: &mut FilteredListCache,
    body_h: f32,
    compact: bool,
    p: theme::Palette,
) {
    let total_changed = a
        .added
        .len()
        .saturating_add(a.modified.len())
        .saturating_add(a.removed.len());

    let scroll_h = body_h.max(80.0_f32);
    let query = filter.trim().to_ascii_lowercase();
    let source_sig = total_changed.saturating_add(a.unchanged);
    if !cache.matches(rev.id, FilterCacheKind::Archive, source_sig, &query) {
        cache.archive_rows.clear();
        let groups: [(u8, &[String]); 3] = [(0, &a.added), (1, &a.modified), (2, &a.removed)];
        for (group_id, entries) in groups {
            let header_pos = cache.archive_rows.len();
            let mut matched_count = 0usize;
            for (idx, path) in entries.iter().enumerate() {
                if query.is_empty() || contains_ascii_ci(path, &query) {
                    if matched_count == 0 {
                        cache.archive_rows.push(ArchiveVirtualRow::SectionHeader {
                            group: group_id,
                            count: 0,
                        });
                    }
                    cache.archive_rows.push(ArchiveVirtualRow::Entry {
                        group: group_id,
                        idx,
                    });
                    matched_count += 1;
                }
            }
            if matched_count > 0 {
                cache.archive_rows[header_pos] = ArchiveVirtualRow::SectionHeader {
                    group: group_id,
                    count: matched_count,
                };
            }
        }
        if a.unchanged > 0 {
            cache
                .archive_rows
                .push(ArchiveVirtualRow::UnchangedFooter { count: a.unchanged });
        }
        cache.key = Some((rev.id, FilterCacheKind::Archive, source_sig, query));
    }

    let has_any_entries = cache
        .archive_rows
        .iter()
        .any(|r| matches!(r, ArchiveVirtualRow::Entry { .. }));

    let avail_w = ui.available_width().max(140.0_f32);
    let mut bottom_fade: Option<(Rect, usize)> = None;
    let frame_resp = egui::Frame::new()
        .fill(p.field)
        .stroke(Stroke::new(0.85_f32, p.hairline))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(6, 4))
        .show(ui, |ui| {
            let inner_w = (avail_w - 14.0_f32).max(120.0_f32);
            ui.set_width(inner_w);
            if !has_any_entries {
                ui.set_min_height((scroll_h - 10.0_f32).max(48.0_f32));
                ui.add_space(4.0_f32);
                if total_changed == 0 {
                    paint_calm_notice(ui, "No file entries changed inside archive.", p);
                } else {
                    paint_calm_filter_notice(
                        ui,
                        "No archive entries match the active filter.",
                        filter,
                        p,
                    );
                }
                if a.unchanged > 0 {
                    ui.add_space(4.0_f32);
                    let noun = if a.unchanged == 1 { "file" } else { "files" };
                    ui.label(
                        RichText::new(format!("{} unchanged {noun} in archive", a.unchanged))
                            .size(11.0_f32)
                            .color(p.muted),
                    );
                }
                return;
            }

            let viewport_h = (scroll_h - 10.0_f32).max(60.0_f32);
            let row_count = cache.archive_rows.len();
            let rows_total_h = row_count as f32 * ROW_H_ARCHIVE;
            let bottom_clearance = if rows_total_h > viewport_h + 2.0_f32 {
                ARCHIVE_BOTTOM_CLEARANCE
            } else {
                0.0_f32
            };
            let scroll_total_h = rows_total_h + bottom_clearance;

            ui.spacing_mut().item_spacing.y = 0.0_f32;
            let prev_clip_margin = ui.visuals().clip_rect_margin;
            ui.visuals_mut().clip_rect_margin = 0.0_f32;
            let scroll_out = egui::ScrollArea::vertical()
                .id_salt(("delta-archive-scroll", rev.id))
                .min_scrolled_height(viewport_h)
                .max_height(viewport_h)
                .auto_shrink([false, false])
                .show_viewport(ui, |ui, viewport| {
                    ui.spacing_mut().item_spacing.y = 0.0_f32;
                    ui.set_height(scroll_total_h);
                    if row_count == 0 {
                        return;
                    }
                    let vy0 = viewport.min.y.max(0.0_f32);
                    let vy1 = viewport.max.y.max(vy0);
                    if !vy0.is_finite() || !vy1.is_finite() {
                        return;
                    }
                    let vis_start =
                        ((vy0 / ROW_H_ARCHIVE).floor().max(0.0_f32) as usize).min(row_count);
                    let vis_end = ((vy1 / ROW_H_ARCHIVE).ceil().max(0.0_f32) as usize)
                        .saturating_add(1)
                        .min(row_count);
                    if vis_start >= vis_end {
                        return;
                    }

                    let content_top = ui.max_rect().top();
                    let y_min = content_top + vis_start as f32 * ROW_H_ARCHIVE;
                    let y_max =
                        (content_top + vis_end as f32 * ROW_H_ARCHIVE).max(content_top + vy1);
                    let sub_rect = Rect::from_x_y_ranges(ui.max_rect().x_range(), y_min..=y_max);
                    if !sub_rect.is_finite() || !sub_rect.is_positive() {
                        return;
                    }

                    ui.scope_builder(egui::UiBuilder::new().max_rect(sub_rect), |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0_f32;
                        let row_w = ui.available_width().max(120.0_f32);
                        for vis_idx in vis_start..vis_end {
                            let Some(&vrow) = cache.archive_rows.get(vis_idx) else {
                                continue;
                            };
                            let (_, r) = ui.allocate_space(vec2(row_w, ROW_H_ARCHIVE));
                            if !ui.is_rect_visible(r) {
                                continue;
                            }
                            let row_clip = r.intersect(ui.clip_rect());
                            if !row_clip.is_positive() {
                                continue;
                            }
                            let painter = ui.painter().with_clip_rect(row_clip);
                            match vrow {
                                ArchiveVirtualRow::SectionHeader { group, count } => {
                                    let (heading, tone) = match group {
                                        0 => ("ADDED FILES", theme::GREEN),
                                        1 => ("MODIFIED FILES", p.amber),
                                        _ => ("REMOVED FILES", theme::CORAL),
                                    };
                                    let ink = p.ink_on(tone, p.field);
                                    let g = painter.layout_no_wrap(
                                        format!("{heading} ({count})"),
                                        FontId::new(9.8_f32, theme::font_mono_bold()),
                                        ink,
                                    );
                                    painter.galley(
                                        pos2(
                                            r.left() + 4.0_f32,
                                            r.center().y - g.size().y * 0.5_f32,
                                        ),
                                        g,
                                        ink,
                                    );
                                }
                                ArchiveVirtualRow::Entry { group, idx } => {
                                    let (sym, tone, path) = match group {
                                        0 => (
                                            "+",
                                            theme::GREEN,
                                            a.added.get(idx).map(String::as_str).unwrap_or(""),
                                        ),
                                        1 => (
                                            "~",
                                            p.amber,
                                            a.modified.get(idx).map(String::as_str).unwrap_or(""),
                                        ),
                                        _ => (
                                            "−",
                                            theme::CORAL,
                                            a.removed.get(idx).map(String::as_str).unwrap_or(""),
                                        ),
                                    };
                                    if vis_idx % 2 == 1 {
                                        painter.rect_filled(
                                            r,
                                            CornerRadius::same(3),
                                            p.panel.gamma_multiply(0.45_f32),
                                        );
                                    }
                                    let ink = p.ink_on(tone, p.field);
                                    let sym_g = painter.layout_no_wrap(
                                        sym.to_owned(),
                                        FontId::monospace(11.0_f32),
                                        ink,
                                    );
                                    painter.galley(
                                        pos2(
                                            r.left() + 6.0_f32,
                                            r.center().y - sym_g.size().y * 0.5_f32,
                                        ),
                                        sym_g,
                                        ink,
                                    );
                                    let path_x = r.left() + 20.0_f32;
                                    let max_path_w =
                                        (r.right() - path_x - 6.0_f32).max(24.0_f32);
                                    let path_g = WidgetText::from(
                                        RichText::new(path)
                                            .monospace()
                                            .size(10.8_f32)
                                            .color(p.text),
                                    )
                                    .into_galley(
                                        ui,
                                        Some(TextWrapMode::Truncate),
                                        max_path_w,
                                        TextStyle::Small,
                                    );
                                    let clipped = path_g.size().x >= max_path_w - 1.0_f32;
                                    painter.galley(
                                        pos2(path_x, r.center().y - path_g.size().y * 0.5_f32),
                                        path_g,
                                        p.text,
                                    );
                                    if clipped || compact {
                                        ui.interact(
                                            row_clip,
                                            ui.id().with(("archive-row", vis_idx)),
                                            Sense::hover(),
                                        )
                                        .on_hover_text(path);
                                    }
                                }
                                ArchiveVirtualRow::UnchangedFooter { count } => {
                                    let noun = if count == 1 { "file" } else { "files" };
                                    let g = painter.layout_no_wrap(
                                        format!("{count} unchanged {noun} in archive"),
                                        FontId::proportional(10.8_f32),
                                        p.muted,
                                    );
                                    painter.galley(
                                        pos2(
                                            r.left() + 4.0_f32,
                                            r.center().y - g.size().y * 0.5_f32,
                                        ),
                                        g,
                                        p.muted,
                                    );
                                }
                            }
                        }
                    });
                });
            ui.visuals_mut().clip_rect_margin = prev_clip_margin;

            let scroll_rect = scroll_out.inner_rect;
            let content_h = scroll_out.content_size.y;
            let offset_y = scroll_out.state.offset.y;
            let vis_bottom = (offset_y + scroll_rect.height()).max(0.0_f32);
            let overflows_bottom = scroll_rect.is_finite()
                && scroll_rect.is_positive()
                && content_h.is_finite()
                && offset_y.is_finite()
                && vis_bottom.is_finite()
                && rows_total_h > scroll_rect.height() + 2.0_f32
                && vis_bottom < rows_total_h - 2.0_f32
                && vis_bottom < content_h - 2.0_f32;
            if overflows_bottom {
                let fully_visible_rows =
                    (vis_bottom / ROW_H_ARCHIVE).floor().max(0.0_f32) as usize;
                let hidden_below = cache
                    .archive_rows
                    .get(fully_visible_rows.min(row_count)..)
                    .map_or(0, |tail| {
                        tail.iter()
                            .filter(|r| matches!(r, ArchiveVirtualRow::Entry { .. }))
                            .count()
                    });
                bottom_fade = Some((scroll_rect, hidden_below));
            }
        });

    if let Some((scroll_rect, hidden_below)) = bottom_fade {
        paint_archive_bottom_fade(
            ui,
            frame_resp.response.rect,
            scroll_rect,
            hidden_below,
            compact,
            p,
        );
    }
}

/// Paint a 3-stop `40px` bottom scroll-fade mesh (`Shape::mesh`) ramping into a 100% opaque
/// container-fill floor, followed by a subtle `▾ N more` pill in the bottom-right corner
/// whenever archive entries overflow below the scroll viewport.
fn paint_archive_bottom_fade(
    ui: &Ui,
    inner_list_rect: Rect,
    scroll_rect: Rect,
    hidden_below: usize,
    compact: bool,
    p: theme::Palette,
) {
    if !inner_list_rect.is_finite()
        || !inner_list_rect.is_positive()
        || !scroll_rect.is_finite()
        || !scroll_rect.is_positive()
    {
        return;
    }
    let clip = ui.clip_rect().intersect(inner_list_rect.shrink(1.0_f32));
    if !clip.is_finite() || !clip.is_positive() {
        return;
    }
    let fade_h = 40.0_f32.min(scroll_rect.height() * 0.5_f32);
    if !fade_h.is_finite() || fade_h < 16.0_f32 || scroll_rect.width() < 40.0_f32 {
        return;
    }
    let bottom = scroll_rect.bottom();
    let top = (bottom - fade_h).max(scroll_rect.top());
    let fade_rect = Rect::from_min_max(
        pos2(scroll_rect.left(), top),
        pos2(scroll_rect.right(), bottom),
    );
    if !fade_rect.is_finite() || !fade_rect.is_positive() {
        return;
    }
    let actual_fade_h = fade_rect.height();
    if !actual_fade_h.is_finite() || actual_fade_h < 16.0_f32 {
        return;
    }

    let y0 = bottom - actual_fade_h;
    let y1 = bottom - (actual_fade_h * 0.45_f32).min(18.0_f32);
    let y2 = (bottom - 7.0_f32).max(y1);
    let y3 = (bottom + 1.0_f32)
        .min(inner_list_rect.bottom() - 1.0_f32)
        .max(bottom);

    let bg = p.field;
    let (r, g, b) = (bg.r(), bg.g(), bg.b());
    let c0 = Color32::from_rgba_unmultiplied(r, g, b, 0);
    let c1 = Color32::from_rgba_unmultiplied(r, g, b, 185);
    let c2 = Color32::from_rgb(r, g, b);

    let left = fade_rect.left();
    let right = fade_rect.right();
    let mut mesh = egui::Mesh::default();
    mesh.reserve_vertices(8);
    mesh.reserve_triangles(6);
    mesh.colored_vertex(pos2(left, y0), c0);
    mesh.colored_vertex(pos2(right, y0), c0);
    mesh.colored_vertex(pos2(left, y1), c1);
    mesh.colored_vertex(pos2(right, y1), c1);
    mesh.colored_vertex(pos2(left, y2), c2);
    mesh.colored_vertex(pos2(right, y2), c2);
    mesh.colored_vertex(pos2(left, y3), c2);
    mesh.colored_vertex(pos2(right, y3), c2);
    mesh.add_triangle(0, 1, 3);
    mesh.add_triangle(0, 3, 2);
    mesh.add_triangle(2, 3, 5);
    mesh.add_triangle(2, 5, 4);
    mesh.add_triangle(4, 5, 7);
    mesh.add_triangle(4, 7, 6);

    let painter = ui.painter().with_clip_rect(clip);
    painter.add(Shape::mesh(mesh));

    if !compact
        && hidden_below > 0
        && scroll_rect.height() >= 72.0_f32
        && scroll_rect.width() >= 180.0_f32
    {
        let label = format!("▾ {hidden_below} more");
        let galley = WidgetText::from(
            RichText::new(label)
                .monospace()
                .size(9.2_f32)
                .color(p.muted),
        )
        .into_galley(
            ui,
            Some(TextWrapMode::Extend),
            f32::INFINITY,
            TextStyle::Small,
        );
        let gsz = galley.size();
        let pill_w = (gsz.x + 12.0_f32).ceil();
        let pill_h = (gsz.y + 3.0_f32).clamp(14.0_f32, 18.0_f32);
        let pill_right =
            (scroll_rect.right() - 14.0_f32).max(scroll_rect.left() + pill_w + 4.0_f32);
        let pill_rect = Rect::from_min_size(
            pos2(pill_right - pill_w, bottom - pill_h - 6.0_f32),
            vec2(pill_w, pill_h),
        );
        if pill_rect.is_finite() && pill_rect.is_positive() {
            let pill_stroke = if p.dark {
                p.border
            } else {
                p.border.lerp_to_gamma(p.muted, 0.65_f32)
            };
            painter.rect_filled(pill_rect, CornerRadius::same(7), p.panel);
            painter.rect_stroke(
                pill_rect,
                CornerRadius::same(7),
                Stroke::new(0.8_f32, pill_stroke),
                StrokeKind::Inside,
            );
            painter.galley(
                pos2(
                    pill_rect.center().x - gsz.x * 0.5_f32,
                    pill_rect.center().y - gsz.y * 0.5_f32,
                ),
                galley,
                p.muted,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// SummaryOnly & Loading Fallback (Zero 60Hz Spinner!)
// ---------------------------------------------------------------------------

pub(super) fn paint_summary_only_body(
    ui: &mut Ui,
    rev: &FileRevision,
    delta: Option<&DeltaResult>,
    detail: &str,
    body_h: f32,
    p: theme::Palette,
    dark: bool,
) {
    let avail_w = ui.available_width().max(140.0_f32);
    let headline = delta.map(|d| d.headline.as_str()).unwrap_or("");
    egui::Frame::new()
        .fill(p.field)
        .stroke(Stroke::new(0.85_f32, p.hairline))
        .corner_radius(CornerRadius::same(7))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width((avail_w - 24.0_f32).max(120.0_f32));
            ui.set_min_height((body_h - 22.0_f32).min(110.0_f32).max(68.0_f32));
            ui.spacing_mut().item_spacing.y = 6.0_f32;

            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0_f32;
                let (mono_rect, _) =
                    ui.allocate_exact_size(vec2(44.0_f32, 30.0_f32), Sense::hover());
                let painter = ui.painter().with_clip_rect(mono_rect);
                painter.rect(
                    mono_rect,
                    CornerRadius::same(4),
                    p.plinth,
                    Stroke::new(0.8_f32, p.border),
                    StrokeKind::Inside,
                );
                paint_monogram_mini_thumb(&painter, mono_rect, rev, p.accent, p, dark);

                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 2.0_f32;
                    let title = if !headline.trim().is_empty() {
                        headline
                    } else {
                        rev.short_name()
                    };
                    ui.add(
                        egui::Label::new(design::semibold(title, 12.5_f32).color(p.text)).wrap(),
                    );
                    if let Some(bd) = rev.byte_delta() {
                        ui.label(
                            RichText::new(format!("Size delta {}", format_byte_delta(bd)))
                                .monospace()
                                .size(10.5_f32)
                                .color(p.muted),
                        );
                    }
                });
            });

            if !detail.trim().is_empty() {
                ui.add(
                    egui::Label::new(RichText::new(detail).size(12.0_f32).color(p.text)).wrap(),
                );
            }
            let desc = rev.description.trim();
            if !desc.is_empty() && desc != detail.trim() && desc != headline.trim() {
                ui.add(
                    egui::Label::new(RichText::new(desc).size(11.5_f32).color(p.muted)).wrap(),
                );
            }
        });
}

pub(super) fn paint_loading_body(
    ui: &mut Ui,
    rev: &FileRevision,
    body_h: f32,
    p: theme::Palette,
    dark: bool,
) {
    let avail_w = ui.available_width().max(140.0_f32);
    let card_h = body_h.min(132.0_f32).max(84.0_f32);
    egui::Frame::new()
        .fill(p.plinth)
        .stroke(Stroke::new(0.85_f32, p.hairline))
        .corner_radius(CornerRadius::same(7))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_width((avail_w - 24.0_f32).max(120.0_f32));
            ui.set_min_height((card_h - 20.0_f32).max(56.0_f32));
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0_f32;
                let (mono_rect, _) =
                    ui.allocate_exact_size(vec2(48.0_f32, 32.0_f32), Sense::hover());
                let painter = ui.painter().with_clip_rect(mono_rect);
                painter.rect(
                    mono_rect,
                    CornerRadius::same(4),
                    p.panel,
                    Stroke::new(0.8_f32, p.border),
                    StrokeKind::Inside,
                );
                paint_monogram_mini_thumb(&painter, mono_rect, rev, p.accent, p, dark);

                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 3.0_f32;
                    ui.label(
                        design::semibold("Computing visual delta…", 12.2_f32).color(p.text),
                    );
                    let meta = match rev.byte_delta() {
                        Some(bd) => format!(
                            "{} · {} · {}",
                            rev.short_name(),
                            rev.rev_badge(),
                            format_byte_delta(bd)
                        ),
                        None => format!("{} · {}", rev.short_name(), rev.rev_badge()),
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(meta)
                                .monospace()
                                .size(10.5_f32)
                                .color(p.muted),
                        )
                        .truncate(),
                    );
                });
            });
        });
}
