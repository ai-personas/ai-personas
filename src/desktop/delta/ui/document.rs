//! Document preview & diff inspector body (rich `ViewerShell` + section pill strip).

use super::hunks::{hunk_highlight_mode_for_rev, paint_virtualized_hunks};
use super::paint_preview_shell_body;
use super::primitives::{
    measure_micro_inline_pill_width, paint_calm_notice, paint_clickable_micro_inline_pill,
    paint_micro_inline_pill, truncate_chars,
};
use super::super::{
    service::DeltaService, DeltaKey, DocumentDeltaData, FileRevision, PreviewSide,
    SectionChangeKind,
};
use super::{DeltaChromeMode, DeltaInspectorState, FilterCacheKind, InspectMode};
use crate::desktop::{design, theme};
use eframe::egui::{self, vec2, Align, Color32, Ui};

#[derive(Clone, Copy)]
enum SectionPillAction {
    ScrollToOrdinal(usize),
    SwitchToBefore,
}

#[derive(Clone, Copy)]
enum SectionStripMode {
    Preview { has_before: bool },
    Diff,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_document_inspector_body(
    ui: &mut Ui,
    rev: &FileRevision,
    key: &DeltaKey,
    d: &DocumentDeltaData,
    mode: InspectMode,
    service: &mut DeltaService,
    state: &mut DeltaInspectorState,
    body_h: f32,
    chrome: DeltaChromeMode,
    p: theme::Palette,
    dark: bool,
) {
    let compact = chrome == DeltaChromeMode::CompactEmbedded;
    let body_bottom = ui.cursor().min.y + body_h;

    if mode == InspectMode::Preview {
        let has_preview_pills = !d.section_markers.is_empty() || !d.removed_sections.is_empty();
        if has_preview_pills {
            let strip_h = if compact { 20.0_f32 } else { 22.0_f32 };
            let mut action = None;
            ui.allocate_ui_with_layout(
                vec2(ui.available_width().max(120.0_f32), strip_h),
                egui::Layout::left_to_right(Align::Center),
                |ui| {
                    action = paint_document_section_strip(
                        ui,
                        d,
                        SectionStripMode::Preview {
                            has_before: d.preview.before.is_some(),
                        },
                        compact,
                        p,
                    );
                },
            );
            let prev_side = state.preview_side;
            match action {
                Some(SectionPillAction::ScrollToOrdinal(ord)) => {
                    state.preview_side = PreviewSide::After;
                    state.pending_section_scroll = Some((key.clone(), ord));
                }
                Some(SectionPillAction::SwitchToBefore) if d.preview.before.is_some() => {
                    state.preview_side = PreviewSide::Before;
                }
                _ => {}
            }
            if state.preview_side != prev_side {
                ui.ctx().request_repaint();
            }
        }

        let preview_h = (body_bottom - ui.cursor().min.y).max(80.0_f32);
        paint_preview_shell_body(
            ui,
            rev,
            key,
            &d.preview,
            Some(&d.section_markers),
            service,
            state,
            preview_h,
            chrome,
            p,
            dark,
        );
        return;
    }

    // Diff mode: section pills ONLY when sections changed, followed by virtualized hunks
    let has_sections = !d.added_sections.is_empty()
        || !d.modified_sections.is_empty()
        || !d.removed_sections.is_empty();
    if has_sections {
        let strip_h = if compact { 20.0_f32 } else { 22.0_f32 };
        ui.allocate_ui_with_layout(
            vec2(ui.available_width().max(120.0_f32), strip_h),
            egui::Layout::left_to_right(Align::Center),
            |ui| {
                let _ = paint_document_section_strip(ui, d, SectionStripMode::Diff, compact, p);
            },
        );
    }

    let trunc_h = if d.truncated { 20.0_f32 } else { 0.0_f32 };
    let diff_h = (body_bottom - ui.cursor().min.y - trunc_h).max(80.0_f32);
    if d.hunks.is_empty() {
        let msg = format!(
            "{} · +{} added · −{} removed lines",
            d.format_label, d.added_lines, d.removed_lines
        );
        paint_calm_notice(ui, &msg, p);
    } else {
        let hl_mode = hunk_highlight_mode_for_rev(rev, Some(&d.format_label));
        paint_virtualized_hunks(
            ui,
            ("delta-doc-hunks", rev.id),
            rev.id,
            FilterCacheKind::Document,
            &d.hunks,
            hl_mode,
            &mut state.filter,
            &mut state.filter_cache,
            diff_h,
            compact,
            p,
            dark,
        );
    }

    if d.truncated {
        ui.label(
            design::italic(
                "Diff truncated to preview budget · full file retained in workspace",
                10.5_f32,
            )
            .color(p.muted),
        );
    }
}

fn paint_document_section_strip(
    ui: &mut Ui,
    d: &DocumentDeltaData,
    mode: SectionStripMode,
    compact: bool,
    p: theme::Palette,
) -> Option<SectionPillAction> {
    const CHIP_GAP: f32 = 4.0_f32;
    const MAX_VISIBLE_CHIPS: usize = 30;
    let max_chars: usize = if compact { 20 } else { 28 };
    let max_w = (ui.available_width() - 1.0_f32).max(0.0_f32);
    if max_w < 16.0_f32 {
        return None;
    }

    struct SectionChip {
        label: String,
        hover_text: String,
        tone: Color32,
        width: f32,
        action: Option<SectionPillAction>,
    }

    let total_sections = match mode {
        SectionStripMode::Preview { .. } => d
            .section_markers
            .len()
            .saturating_add(d.removed_sections.len()),
        SectionStripMode::Diff => d
            .added_sections
            .len()
            .saturating_add(d.modified_sections.len())
            .saturating_add(d.removed_sections.len()),
    };
    if total_sections == 0 {
        return None;
    }

    let mut visible: Vec<SectionChip> = Vec::new();
    let mut used_w = 0.0_f32;
    {
        let ui_ref: &Ui = ui;
        let mut try_push = |sym: &str,
                            title: &str,
                            hover_text: String,
                            tone: Color32,
                            action: Option<SectionPillAction>|
         -> bool {
            if visible.len() >= MAX_VISIBLE_CHIPS {
                return false;
            }
            let label = format!("{sym}{}", truncate_chars(title, max_chars));
            let width = measure_micro_inline_pill_width(ui_ref, &label, false);
            let next_w = if visible.is_empty() {
                width
            } else {
                used_w + CHIP_GAP + width
            };
            if next_w <= max_w {
                used_w = next_w;
                visible.push(SectionChip {
                    label,
                    hover_text,
                    tone,
                    width,
                    action,
                });
                true
            } else {
                false
            }
        };

        match mode {
            SectionStripMode::Preview { has_before } => {
                let mut fits = true;
                for m in &d.section_markers {
                    let (sym, kind_lbl, tone) = match &m.kind {
                        SectionChangeKind::Added => ("+", "Added section", theme::GREEN),
                        SectionChangeKind::Modified => ("~", "Updated section", p.amber),
                    };
                    if !try_push(
                        sym,
                        &m.title,
                        format!("{kind_lbl}: {} · click to jump", m.title),
                        tone,
                        Some(SectionPillAction::ScrollToOrdinal(m.ordinal)),
                    ) {
                        fits = false;
                        break;
                    }
                }
                if fits {
                    for sec in &d.removed_sections {
                        let hover_text = if has_before {
                            format!("Removed section: {sec} · click to view Before")
                        } else {
                            format!("Removed section: {sec}")
                        };
                        if !try_push(
                            "−",
                            sec,
                            hover_text,
                            theme::CORAL,
                            has_before.then_some(SectionPillAction::SwitchToBefore),
                        ) {
                            break;
                        }
                    }
                }
            }
            SectionStripMode::Diff => {
                let groups: [(&str, &str, &[String], Color32); 3] = [
                    ("+", "Added section", d.added_sections.as_slice(), theme::GREEN),
                    ("~", "Updated section", d.modified_sections.as_slice(), p.amber),
                    ("−", "Removed section", d.removed_sections.as_slice(), theme::CORAL),
                ];
                'outer: for (sym, hover_prefix, sections, tone) in groups {
                    for sec in sections {
                        if !try_push(sym, sec, format!("{hover_prefix}: {sec}"), tone, None) {
                            break 'outer;
                        }
                    }
                }
            }
        }
    }

    let mut hidden_count = total_sections.saturating_sub(visible.len());
    if hidden_count > 0 {
        while !visible.is_empty() {
            let badge_label = format!("+{hidden_count}");
            let badge_w = measure_micro_inline_pill_width(ui, &badge_label, true);
            if used_w + CHIP_GAP + badge_w <= max_w {
                break;
            }
            if let Some(popped) = visible.pop() {
                used_w = if visible.is_empty() {
                    0.0_f32
                } else {
                    (used_w - popped.width - CHIP_GAP).max(0.0_f32)
                };
                hidden_count = total_sections.saturating_sub(visible.len());
            }
        }
    }

    let mut triggered: Option<SectionPillAction> = None;
    ui.spacing_mut().item_spacing.x = CHIP_GAP;
    for chip in &visible {
        if let Some(act) = chip.action {
            let resp = paint_clickable_micro_inline_pill(ui, &chip.label, chip.tone, false, p)
                .on_hover_text(&chip.hover_text);
            if resp.clicked() {
                triggered = Some(act);
            }
        } else {
            paint_micro_inline_pill(ui, &chip.label, chip.tone, false, p)
                .on_hover_text(&chip.hover_text);
        }
    }

    if hidden_count > 0 {
        let badge_label = if visible.is_empty() {
            format!("§ {hidden_count}")
        } else {
            format!("+{hidden_count}")
        };
        let badge_w = measure_micro_inline_pill_width(ui, &badge_label, true);
        let needed_w = if visible.is_empty() {
            badge_w
        } else {
            used_w + CHIP_GAP + badge_w
        };
        if needed_w <= max_w {
            let shown_count = visible.len();
            paint_micro_inline_pill(ui, &badge_label, p.muted, true, p).on_hover_ui(|ui| {
                let mut lines: Vec<String> = Vec::with_capacity(hidden_count.min(12) + 2);
                let noun = if hidden_count == 1 {
                    "section"
                } else {
                    "sections"
                };
                lines.push(if shown_count == 0 {
                    format!("{hidden_count} changed {noun}:")
                } else {
                    format!("{hidden_count} more changed {noun}:")
                });
                append_hidden_section_lines(&mut lines, d, mode, shown_count);
                if hidden_count > 12 {
                    lines.push(format!("… and {} more", hidden_count - 12));
                }
                ui.label(lines.join("\n"));
            });
        }
    }

    triggered
}

fn append_hidden_section_lines(
    lines: &mut Vec<String>,
    d: &DocumentDeltaData,
    mode: SectionStripMode,
    shown_count: usize,
) {
    match mode {
        SectionStripMode::Preview { .. } => {
            let hidden_iter = d
                .section_markers
                .iter()
                .map(|m| {
                    let sym = match &m.kind {
                        SectionChangeKind::Added => "+",
                        SectionChangeKind::Modified => "~",
                    };
                    (sym, m.title.as_str())
                })
                .chain(d.removed_sections.iter().map(|s| ("−", s.as_str())))
                .skip(shown_count);
            for (sym, sec) in hidden_iter.take(12) {
                lines.push(format!("{sym} {sec}"));
            }
        }
        SectionStripMode::Diff => {
            let hidden_iter = d
                .added_sections
                .iter()
                .map(|s| ("+", s.as_str()))
                .chain(d.modified_sections.iter().map(|s| ("~", s.as_str())))
                .chain(d.removed_sections.iter().map(|s| ("−", s.as_str())))
                .skip(shown_count);
            for (sym, sec) in hidden_iter.take(12) {
                lines.push(format!("{sym} {sec}"));
            }
        }
    }
}
