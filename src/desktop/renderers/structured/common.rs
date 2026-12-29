//! Shared constants, presentation chrome, highlighting, and copy helpers for
//! structured data renderers.

use crate::desktop::renderers::{FileProbe, ShellAction};
use crate::desktop::{design, document, theme};
use eframe::egui::{self, Align, Color32, FontId, Pos2, Rect, RichText, Stroke, Ui};
use std::path::Path;

pub(super) const MAX_STRUCTURED_BYTES: u64 = 24 * 1024 * 1024;
pub(super) const MAX_TREE_NODES: usize = 250_000;

pub(super) fn safe_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub(super) fn lower_basename(probe: &FileProbe) -> String {
    Path::new(&probe.filename)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(&probe.filename)
        .to_ascii_lowercase()
}

pub(super) fn format_count(n: usize) -> String {
    crate::desktop::fmt::format_count(n as u64)
}

pub(super) fn counted(n: usize, singular: &str, plural: &str) -> String {
    crate::desktop::fmt::counted(n as u64, singular, plural)
}

pub(super) fn single_line_excerpt(text: &str, max_chars: usize) -> String {
    let mut out = String::with_capacity(max_chars.min(text.len()) + 3);
    let mut count = 0_usize;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if count >= max_chars {
            let next = if ch == '\r' || ch == '\n' { ' ' } else { ch };
            return document::truncate_head(out, Some(next), max_chars);
        }
        if ch == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push(' ');
            count += 1;
        } else if ch == '\n' || ch == '\t' {
            out.push(' ');
            count += 1;
        } else {
            out.push(ch);
            count += 1;
        }
    }
    out
}

pub(super) fn chip_pill(ui: &mut Ui, text: &str, fill: Color32, stroke: Color32, fg: Color32) {
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(0.75_f32, stroke))
        .corner_radius(4)
        .inner_margin(egui::Margin::symmetric(6, 1))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(design::mono_bold(text, 11.0_f32).color(fg))
                    .wrap_mode(egui::TextWrapMode::Extend)
                    .selectable(false),
            );
        });
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_badge_in_row(
    painter: &egui::Painter,
    left: f32,
    center_y: f32,
    text: &str,
    fill: Color32,
    stroke: Color32,
    fg: Color32,
    max_w: f32,
) -> f32 {
    if max_w < 18.0_f32 {
        return 0.0_f32;
    }
    let font = FontId::new(10.5_f32, theme::font_mono_bold());
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, fg);
    job.wrap.max_width = (max_w - 10.0_f32).max(8.0_f32);
    job.wrap.max_rows = 1;
    let galley = painter.layout_job(job);
    let w = (galley.size().x + 9.0_f32).min(max_w);
    let h = (galley.size().y + 3.0_f32).clamp(15.0_f32, 18.0_f32);
    let rect = Rect::from_min_size(Pos2::new(left, center_y - h * 0.5_f32), egui::vec2(w, h));
    painter.rect_filled(rect, 3, fill);
    painter.rect_stroke(
        rect,
        3,
        Stroke::new(0.75_f32, stroke),
        egui::StrokeKind::Inside,
    );
    painter.galley(
        Pos2::new(
            rect.left() + 4.5_f32,
            rect.center().y - galley.size().y * 0.5_f32,
        ),
        galley,
        fg,
    );
    w
}

pub(super) fn contains_ascii_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle_lower.as_bytes();
    if nb.is_empty() {
        return true;
    }
    if nb.len() > hb.len() {
        return false;
    }
    let first = nb[0];
    let end = hb.len() - nb.len();
    let mut i = 0_usize;
    while i <= end {
        if hb[i].to_ascii_lowercase() == first && hb[i..i + nb.len()].eq_ignore_ascii_case(nb) {
            return true;
        }
        i += 1;
    }
    false
}

pub(super) fn contains_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle_lower.is_ascii() {
        contains_ascii_ignore_case(haystack, needle_lower)
    } else {
        haystack.to_lowercase().contains(needle_lower)
    }
}

pub(super) fn lazy_hover_text(
    resp: egui::Response,
    make_text: impl FnOnce() -> String,
) -> egui::Response {
    resp.on_hover_ui(|ui| {
        ui.set_max_width(ui.spacing().tooltip_width);
        ui.add(egui::Label::new(make_text()));
    })
}

fn append_highlighted(
    job: &mut egui::text::LayoutJob,
    text: &str,
    needle: &str,
    base: egui::TextFormat,
    hl_bg: Color32,
) {
    if needle.is_empty() {
        job.append(text, 0.0_f32, base);
        return;
    }
    if text.is_ascii() && needle.is_ascii() {
        let tb = text.as_bytes();
        let nb = needle.as_bytes();
        let nlen = nb.len();
        let mut cursor = 0_usize;
        let mut i = 0_usize;
        while i + nlen <= tb.len() {
            if tb[i].to_ascii_lowercase() == nb[0]
                && tb[i..i + nlen].eq_ignore_ascii_case(nb)
            {
                if i > cursor {
                    job.append(&text[cursor..i], 0.0_f32, base.clone());
                }
                job.append(
                    &text[i..i + nlen],
                    0.0_f32,
                    egui::TextFormat {
                        background: hl_bg,
                        ..base.clone()
                    },
                );
                i += nlen;
                cursor = i;
            } else {
                i += 1;
            }
        }
        if cursor < text.len() {
            job.append(&text[cursor..], 0.0_f32, base);
        }
        return;
    }
    let matches = crate::desktop::renderers::search_kit::find_matches_ci(text, needle);
    if matches.is_empty() {
        job.append(text, 0.0_f32, base);
        return;
    }
    let mut cursor = 0_usize;
    for (start, end) in matches {
        if start < cursor || end > text.len() || start >= end {
            continue;
        }
        if start > cursor {
            job.append(&text[cursor..start], 0.0_f32, base.clone());
        }
        job.append(
            &text[start..end],
            0.0_f32,
            egui::TextFormat {
                background: hl_bg,
                ..base.clone()
            },
        );
        cursor = end;
    }
    if cursor < text.len() {
        job.append(&text[cursor..], 0.0_f32, base);
    }
}

pub(super) fn highlighted_job(
    text: &str,
    needle: &str,
    font_id: FontId,
    color: Color32,
    hl_bg: Color32,
    max_width: f32,
) -> egui::text::LayoutJob {
    let mut job = egui::text::LayoutJob::default();
    job.wrap.max_width = max_width.max(8.0_f32);
    job.wrap.max_rows = 1;
    let base = egui::TextFormat {
        font_id,
        color,
        ..Default::default()
    };
    append_highlighted(&mut job, text, needle, base, hl_bg);
    job
}

pub(super) fn copy_with_toast(
    ctx: &egui::Context,
    actions: &mut Vec<ShellAction>,
    text: String,
    toast_msg: impl Into<String>,
) {
    ctx.copy_text(text.clone());
    actions.push(ShellAction::CopyText(text));
    actions.push(ShellAction::Toast(toast_msg.into()));
}

pub(super) fn rows_to_tsv(rows: &[Vec<String>]) -> String {
    let mut out = String::new();
    for (ri, row) in rows.iter().enumerate() {
        if ri > 0 {
            out.push('\n');
        }
        for (ci, cell) in row.iter().enumerate() {
            if ci > 0 {
                out.push('\t');
            }
            if cell.contains(['\t', '\n', '\r']) {
                out.push_str(&cell.replace(['\r', '\n', '\t'], " "));
            } else {
                out.push_str(cell);
            }
        }
    }
    out
}

pub(super) fn compact_seg_button(
    ui: &mut Ui,
    label: &str,
    active: bool,
    p: theme::Palette,
) -> egui::Response {
    crate::desktop::renderers::chrome_kit::compact_seg_button(ui, label, active, p)
}

pub(super) fn compact_tinted_seg_button(
    ui: &mut Ui,
    label: &str,
    active: bool,
    tone: Color32,
    p: theme::Palette,
) -> egui::Response {
    let dark = ui.visuals().dark_mode;
    let fill = if active {
        tone.gamma_multiply(if dark { 0.22_f32 } else { 0.14_f32 })
    } else {
        Color32::TRANSPARENT
    };
    let fg = if active {
        p.ink_on(tone, fill)
    } else {
        p.ink(tone)
    };
    let rt = if active {
        design::semibold(label, 11.5_f32).color(fg)
    } else {
        design::medium(label, 11.5_f32).color(fg)
    };
    let mut btn = egui::Button::new(rt)
        .small()
        .corner_radius(4)
        .wrap_mode(egui::TextWrapMode::Extend);
    if active {
        btn = btn
            .fill(fill)
            .stroke(Stroke::new(0.75_f32, tone.gamma_multiply(0.48_f32)));
    } else {
        btn = btn.frame_when_inactive(false);
    }
    ui.add(btn)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub(super) fn compact_action_button(
    ui: &mut Ui,
    label: &str,
    p: theme::Palette,
) -> egui::Response {
    ui.add(
        egui::Button::new(design::medium(label, 11.5_f32).color(p.muted))
            .small()
            .corner_radius(4)
            .frame_when_inactive(false)
            .wrap_mode(egui::TextWrapMode::Extend),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub(super) fn clickable_path_pill(
    ui: &mut Ui,
    text: &str,
    fg: Color32,
    p: theme::Palette,
    max_w: f32,
    hover_suffix: &str,
) -> egui::Response {
    let pad_x = 6.0_f32;
    let avail = max_w.max(28.0_f32);
    let mut job = egui::text::LayoutJob::simple_singleline(
        text.to_owned(),
        FontId::monospace(11.0_f32),
        fg,
    );
    job.wrap.max_width = (avail - pad_x * 2.0_f32).max(12.0_f32);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let galley = ui.painter().layout_job(job);
    let pill_w = (galley.size().x + pad_x * 2.0_f32).min(avail);
    let pill_h = 20.0_f32;
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(pill_w, pill_h), egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = resp.hovered();
        let fill = if hovered { p.hover } else { p.plinth };
        let stroke = if hovered {
            p.accent.gamma_multiply(0.45_f32)
        } else {
            p.hairline
        };
        ui.painter().rect_filled(rect, 4, fill);
        ui.painter().rect_stroke(
            rect,
            4,
            Stroke::new(0.75_f32, stroke),
            egui::StrokeKind::Inside,
        );
        let text_pos = Pos2::new(
            rect.left() + pad_x,
            rect.center().y - galley.size().y * 0.5_f32,
        );
        ui.painter().galley(text_pos, galley, fg);
    }
    lazy_hover_text(
        resp.on_hover_cursor(egui::CursorIcon::PointingHand),
        || format!("{text}\n{hover_suffix}"),
    )
}

pub(super) fn hairline_bar_28(
    ui: &mut Ui,
    add_left: impl FnOnce(&mut Ui),
    add_right: impl FnOnce(&mut Ui),
) {
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0_f32;
        ui.add_space(2.0_f32);
        ui.scope(|ui| {
            ui.spacing_mut().interact_size.y = 22.0_f32;
            ui.spacing_mut().item_spacing.x = 4.0_f32;
            ui.spacing_mut().button_padding = egui::vec2(5.0_f32, 2.0_f32);
            egui::Sides::new()
                .height(24.0_f32)
                .spacing(8.0_f32)
                .shrink_left()
                .show(ui, add_left, add_right);
        });
        ui.add_space(1.0_f32);
        design::divider_h(ui);
    });
}

pub(super) fn hairline_bar_26(
    ui: &mut Ui,
    add_left: impl FnOnce(&mut Ui),
    add_right: impl FnOnce(&mut Ui),
) {
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing.y = 0.0_f32;
        ui.add_space(1.0_f32);
        ui.scope(|ui| {
            ui.spacing_mut().interact_size.y = 20.0_f32;
            ui.spacing_mut().item_spacing.x = 4.0_f32;
            ui.spacing_mut().button_padding = egui::vec2(5.0_f32, 1.5_f32);
            egui::Sides::new()
                .height(22.0_f32)
                .spacing(8.0_f32)
                .shrink_left()
                .show(ui, add_left, add_right);
        });
        ui.add_space(2.0_f32);
        design::divider_h(ui);
    });
}

pub(super) fn json_scalar_cell(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::Null => String::new(),
        serde_json::Value::String(s) => s.clone(),
        _ => v.to_string(),
    }
}

fn jsonl_record_entry(
    ui: &mut Ui,
    key: &str,
    value: &serde_json::Value,
    depth: usize,
    needle: &str,
    key_col_base: f32,
) {
    let p = theme::palette(ui);
    let key_w = (key_col_base - (depth as f32) * 10.0_f32)
        .clamp(72.0_f32, key_col_base)
        .min((ui.available_width() * 0.40_f32).max(56.0_f32));

    let render_leaf = |ui: &mut Ui, val_text: &str, val_color: Color32, italic: bool| {
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0_f32;
            let key_job = highlighted_job(
                key,
                needle,
                FontId::proportional(theme::SMALL_TEXT),
                p.muted,
                p.selection,
                key_w,
            );
            ui.allocate_ui_with_layout(
                egui::vec2(key_w, 18.0_f32),
                egui::Layout::left_to_right(Align::Min),
                |ui| {
                    ui.add(egui::Label::new(key_job).truncate());
                },
            );
            ui.label(
                RichText::new(":")
                    .monospace()
                    .size(theme::SMALL_TEXT)
                    .color(p.hairline.lerp_to_gamma(p.muted, 0.45_f32)),
            );
            if italic {
                ui.add(
                    egui::Label::new(
                        design::italic(val_text, theme::SMALL_TEXT).color(val_color),
                    )
                    .selectable(true)
                    .wrap(),
                );
            } else {
                let mut val_job = egui::text::LayoutJob::default();
                let base = egui::TextFormat {
                    font_id: FontId::monospace(theme::SMALL_TEXT),
                    color: val_color,
                    ..Default::default()
                };
                append_highlighted(&mut val_job, val_text, needle, base, p.selection);
                ui.add(egui::Label::new(val_job).selectable(true).wrap());
            }
        });
    };

    match value {
        serde_json::Value::Object(map) => {
            if map.is_empty() {
                render_leaf(ui, "{}", p.muted, false);
            } else if depth == 0 {
                for (k, v) in map {
                    ui.push_id(k, |ui| {
                        jsonl_record_entry(ui, k, v, depth + 1, needle, key_col_base);
                    });
                }
            } else {
                egui::CollapsingHeader::new(
                    design::semibold(
                        format!("{key}  ·  {}", counted(map.len(), "field", "fields")),
                        theme::SMALL_TEXT,
                    )
                    .color(p.text),
                )
                .id_salt(("jsonl-obj", depth, key))
                .default_open(depth < 2 || !needle.is_empty())
                .show(ui, |ui| {
                    for (k, v) in map {
                        ui.push_id(k, |ui| {
                            jsonl_record_entry(ui, k, v, depth + 1, needle, key_col_base);
                        });
                    }
                });
            }
        }
        serde_json::Value::Array(items) => {
            if items.is_empty() {
                render_leaf(ui, "[]", p.muted, false);
            } else if depth == 0 {
                for (i, v) in items.iter().enumerate() {
                    ui.push_id(i, |ui| {
                        jsonl_record_entry(
                            ui,
                            &format!("[{i}]"),
                            v,
                            depth + 1,
                            needle,
                            key_col_base,
                        );
                    });
                }
            } else {
                egui::CollapsingHeader::new(
                    design::semibold(
                        format!("{key}  ·  {}", counted(items.len(), "item", "items")),
                        theme::SMALL_TEXT,
                    )
                    .color(p.text),
                )
                .id_salt(("jsonl-arr", depth, key))
                .default_open(depth < 2 || !needle.is_empty())
                .show(ui, |ui| {
                    for (i, v) in items.iter().enumerate() {
                        ui.push_id(i, |ui| {
                            jsonl_record_entry(
                                ui,
                                &format!("[{i}]"),
                                v,
                                depth + 1,
                                needle,
                                key_col_base,
                            );
                        });
                    }
                });
            }
        }
        serde_json::Value::Null => render_leaf(ui, "null", p.muted, true),
        serde_json::Value::Bool(b) => {
            render_leaf(
                ui,
                if *b { "true" } else { "false" },
                p.ink(theme::BLUE),
                false,
            )
        }
        serde_json::Value::Number(n) => {
            let s = n.to_string();
            render_leaf(ui, &s, p.ink(p.amber), false);
        }
        serde_json::Value::String(s) => {
            render_leaf(ui, s.as_str(), p.ink(theme::GREEN), false);
        }
    }
}

pub(super) fn render_jsonl_record_body(ui: &mut Ui, value: &serde_json::Value, needle: &str) {
    let key_col_base = (ui.available_width() * 0.26_f32).clamp(96.0_f32, 184.0_f32);
    jsonl_record_entry(ui, "Value", value, 0, needle, key_col_base);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_highlighted_preserves_mixed_width_unicode_casefold_text() {
        // 'İ' (2B -> 3B lowercase) + 'İ' (2B -> 3B) + 'K' (3B -> 1B lowercase):
        // Total byte length is 7 in both original and `.to_lowercase()`, while
        // interior char boundaries shift.
        let text = "\u{0130}\u{0130}\u{212A}";
        assert_eq!(text.len(), text.to_lowercase().len());
        let mut job = egui::text::LayoutJob::default();
        let base = egui::TextFormat::default();
        let hl = Color32::YELLOW;
        append_highlighted(&mut job, text, "k", base, hl);
        assert_eq!(job.text, text);
        assert_eq!(job.sections.len(), 2);
        assert_eq!(&job.text[job.sections[1].byte_range.clone()], "\u{212A}");
        assert_eq!(job.sections[1].format.background, hl);
    }
}
