//! Always-Live Real-Time Streaming & Visual Delta Dock (`stage-live-dock`)
//! chrome, ticker bar, `LiveAndChanges` split view, and `LatestChangeCard`
//! pair-collapsing.

use super::super::super::{widgets, TEAL};
use super::super::{
    clock,
    model::{clip, NowState, PersonaNow},
    Action, Actions, Focus, View,
};
use super::{
    actor_display_name, actor_tone, elide_filename_middle_chars,
    flow_dock::show_mode_flow_and_outputs,
    format_bytes, format_rate, format_tool_activity_chip, frame_unix_secs, is_visual_delta,
    mind_card::{
        apply_mind_card_interaction, paint_mind_card_with_delta, show_mode_delta_sequence,
        MindCardInteraction,
    },
    paint_persona_filter_chips, phosphor_caret_color,
    prose::{live_tail_one_line, paint_micro_cadence_spark},
    revision_headline_text, sanitize_single_line_preview, scoped_flow_count, scoped_personas,
    scoped_revision_count, short_format_badge, strip_workspace_prefixes, theater_pill_btn,
    CachedLatestChangeEntry, DockMode, DockOutput, DockSize, LatestChangesCache,
    StreamMonitorState, CORAL,
};
use crate::desktop::{
    delta::{
        self,
        service::{DeltaService, Priority},
        ChangeKind, DeltaResult, DeltaVisual, FileRevision, FileRevisionLedger, RevisionSource,
    },
    design, theme,
};
use eframe::egui::{
    self, pos2, vec2, Align, Color32, CornerRadius, CursorIcon, FontId, Margin, Rect, RichText,
    Sense, Stroke, StrokeKind, TextStyle, TextWrapMode, Ui, WidgetText,
};
use std::{collections::BTreeMap, path::Path};

/// Paint the Always-Live Real-Time Streaming & Visual Delta Dock.
///
/// - When `in_central_panel == false`:
///   - `DockSize::Ticker`: renders a sleek `34px` bottom ticker panel.
///   - `DockSize::Docked`: renders a resizable bottom dock (`default_height 330px`).
///   - `DockSize::Expanded`: returns immediately so the caller renders in `CentralPanel`.
/// - When `in_central_panel == true`: renders directly as a full Stage `CentralPanel`
///   takeover (zero popup/scrim).
#[allow(clippy::too_many_arguments)]
pub(crate) fn show_live_dock(
    ctx: &egui::Context,
    in_central_panel: bool,
    view: &View,
    state: &mut StreamMonitorState,
    timeline_state: &mut super::super::timeline::State,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    selected_rev_id: Option<u64>,
    focus: &mut Focus,
    actions: &mut Actions,
) -> DockOutput {
    let dark = ctx.style().visuals.dark_mode;
    let p = theme::Palette::new(dark);
    let scoped = scoped_personas(view);
    let any_live = scoped.iter().any(|pr| pr.state.is_live());
    let bg = dock_background(p, dark, any_live);

    if in_central_panel {
        return egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(bg)
                    .inner_margin(Margin::symmetric(14, 10)),
            )
            .show(ctx, |ui| {
                show_live_dock_body(
                    ui,
                    true,
                    view,
                    &scoped,
                    state,
                    timeline_state,
                    ledger,
                    delta_service,
                    selected_rev_id,
                    focus,
                    actions,
                    p,
                    dark,
                    bg,
                )
            })
            .inner;
    }

    match state.size {
        DockSize::Expanded => DockOutput::default(),
        DockSize::Ticker => {
            let panel_resp = egui::TopBottomPanel::bottom("stage-live-dock-ticker")
                .resizable(false)
                .exact_height(34.0_f32)
                .show_separator_line(false)
                .frame(
                    egui::Frame::new()
                        .fill(bg)
                        .inner_margin(Margin::symmetric(14, 4)),
                )
                .show(ctx, |ui| {
                    show_ticker_bar(
                        ui,
                        view,
                        &scoped,
                        state,
                        timeline_state,
                        ledger,
                        delta_service,
                        focus,
                        actions,
                        p,
                        dark,
                        bg,
                    )
                });
            paint_dock_top_hairline(ctx, &panel_resp.response, any_live, p);
            panel_resp.inner
        }
        DockSize::Docked => {
            let panel_resp = egui::TopBottomPanel::bottom("stage-live-dock-panel")
                .resizable(true)
                .default_height(330.0_f32)
                .height_range(200.0_f32..=620.0_f32)
                .show_separator_line(false)
                .frame(
                    egui::Frame::new()
                        .fill(bg)
                        .inner_margin(Margin::symmetric(12, 5)),
                )
                .show(ctx, |ui| {
                    let (_, body_rect) =
                        ui.allocate_space(ui.available_size().max(egui::Vec2::ZERO));
                    let mut body_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .id_salt("stage-live-dock-body")
                            .max_rect(body_rect)
                            .layout(egui::Layout::top_down(Align::Min)),
                    );
                    show_live_dock_body(
                        &mut body_ui,
                        false,
                        view,
                        &scoped,
                        state,
                        timeline_state,
                        ledger,
                        delta_service,
                        selected_rev_id,
                        focus,
                        actions,
                        p,
                        dark,
                        bg,
                    )
                });
            paint_dock_top_hairline(ctx, &panel_resp.response, any_live, p);
            panel_resp.inner
        }
    }
}

fn dock_background(p: theme::Palette, dark: bool, any_live: bool) -> Color32 {
    if any_live {
        p.panel
            .lerp_to_gamma(TEAL, if dark { 0.028_f32 } else { 0.018_f32 })
    } else {
        p.panel
    }
}

fn paint_dock_top_hairline(
    ctx: &egui::Context,
    resp: &egui::Response,
    any_live: bool,
    p: theme::Palette,
) {
    let r = resp.rect;
    let top_stroke = if any_live {
        p.border.lerp_to_gamma(p.ink(TEAL), 0.35_f32)
    } else {
        p.border
    };
    ctx.layer_painter(resp.layer_id).line_segment(
        [pos2(r.left(), r.top() + 0.5_f32), pos2(r.right(), r.top() + 0.5_f32)],
        Stroke::new(1.0_f32, top_stroke),
    );
}

fn latest_scoped_revision<'a>(
    view: &View<'a>,
    ledger: &'a FileRevisionLedger,
) -> Option<&'a FileRevision> {
    match view.scope_work {
        Some(wid) => ledger
            .latest_indices_for_work(wid, 1)
            .last()
            .and_then(|&idx| ledger.revisions.get(idx)),
        None => ledger.revisions.last(),
    }
}

fn latest_scoped_for_persona<'a>(
    ledger: &'a FileRevisionLedger,
    persona_id: &str,
    scope_work: Option<&str>,
) -> Option<&'a FileRevision> {
    match scope_work {
        Some(wid) => ledger.by_persona.get(persona_id).and_then(|idxs| {
            idxs.iter()
                .rev()
                .filter_map(|&idx| ledger.revisions.get(idx))
                .find(|rev| rev.work_id == wid)
        }),
        None => ledger.latest_for_persona(persona_id),
    }
}

fn scoped_persona_revision_count(
    ledger: &FileRevisionLedger,
    persona_id: &str,
    scope_work: Option<&str>,
) -> usize {
    match scope_work {
        Some(wid) => ledger.by_persona.get(persona_id).map_or(0, |idxs| {
            idxs.iter()
                .filter_map(|&idx| ledger.revisions.get(idx))
                .filter(|rev| rev.work_id == wid)
                .count()
        }),
        None => ledger.persona_revision_count(persona_id),
    }
}

const LATEST_CHANGES_COLLAPSED_ID: &str = "stage-dock-latest-changes-collapsed";

#[inline]
fn resolve_latest_change_card<'a>(
    ledger: &'a FileRevisionLedger,
    entry: CachedLatestChangeEntry,
) -> Option<LatestChangeCard<'a>> {
    ledger.revision_by_id(entry.rev_id).map(|rev| LatestChangeCard {
        rev,
        paired_rev_id: entry.paired_rev_id,
        source_tag: entry.source_tag,
    })
}

fn latest_changes_collapsed_override(ctx: &egui::Context) -> Option<bool> {
    ctx.data(|d| d.get_temp::<bool>(egui::Id::new(LATEST_CHANGES_COLLAPSED_ID)))
}

fn set_latest_changes_collapsed(ctx: &egui::Context, collapsed: bool) {
    ctx.data_mut(|d| d.insert_temp(egui::Id::new(LATEST_CHANGES_COLLAPSED_ID), collapsed));
}

/// Strip raw inline Markdown delimiters (`**`, `__`, `` ` ``) from single-line
/// previews so ticker & relay snippets like `Issued **`EC1-SMT-five-board.zip`**`
/// render cleanly as `Issued EC1-SMT-five-board.zip`.
fn strip_inline_markdown_markers(s: &str) -> String {
    if !s.contains(['*', '_', '`']) {
        return s.to_owned();
    }
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < n {
        let c = chars[i];
        if c == '`' {
            i += 1;
            continue;
        }
        if c == '*' && i + 1 < n && chars[i + 1] == '*' {
            if i + 2 < n && chars[i + 2] == '*' {
                i += 3;
            } else {
                i += 2;
            }
            continue;
        }
        if c == '_' && i + 1 < n && chars[i + 1] == '_' {
            let prev_alnum = i > 0 && chars[i - 1].is_alphanumeric();
            let next_alnum = i + 2 < n && chars[i + 2].is_alphanumeric();
            if !prev_alnum || !next_alnum {
                i += 2;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    if out.contains("  ") {
        let mut collapsed = String::with_capacity(out.len());
        let mut prev_space = false;
        for ch in out.chars() {
            if ch == ' ' {
                if !prev_space {
                    collapsed.push(' ');
                    prev_space = true;
                }
            } else {
                collapsed.push(ch);
                prev_space = false;
            }
        }
        return collapsed.trim().to_owned();
    }
    out.trim().to_owned()
}

pub(super) fn sanitize_plain_single_line_preview(raw: &str) -> String {
    strip_inline_markdown_markers(&sanitize_single_line_preview(raw))
}

/// Stationary 3-state Dock size segmented control rendered in invariant left-to-right
/// order (`Ticker | Dock | Full`), highlighting ONLY the currently active mode.
/// Note: callers lay out right-to-left (`Layout::right_to_left` or `Sides` right slot),
/// so buttons are added in reverse order (`Full`, `Dock`, `Ticker`) to stay pixel-stationary.
fn paint_dock_size_segmented_rtl(
    ui: &mut Ui,
    current_size: DockSize,
    any_live: bool,
    p: theme::Palette,
    dark: bool,
) -> Option<DockSize> {
    let active_tone = if any_live { TEAL } else { p.accent };
    let mut picked: Option<DockSize> = None;
    let items = [
        (
            DockSize::Expanded,
            "Full",
            "Expand Live Dock into Stage Canvas",
        ),
        (DockSize::Docked, "Dock", "Show resizable Always-Live Bottom Dock"),
        (DockSize::Ticker, "Ticker", "Collapse to 34px bottom live ticker"),
    ];
    for (sz, label, tip) in items {
        let active = current_size == sz;
        if theater_pill_btn(ui, label, active, active_tone, p, dark)
            .on_hover_text(tip)
            .clicked()
            && !active
        {
            picked = Some(sz);
        }
    }
    picked
}

fn scoped_total_bps(ordered: &[&PersonaNow], state: &StreamMonitorState) -> f32 {
    ordered
        .iter()
        .filter(|pr| pr.state.is_live())
        .filter_map(|pr| state.trace(&pr.id))
        .map(|t| t.bytes_per_sec)
        .filter(|v| v.is_finite() && *v > 0.0_f32)
        .sum()
}

fn paint_live_overflow_header_pill(
    ui: &mut Ui,
    hidden_live: usize,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let label = format!("+{hidden_live} live ›");
    let fill = widgets::dual_wash(p, dark, TEAL);
    let ink = p.ink_on(TEAL, fill);
    let g = WidgetText::from(design::mono_bold(label, 9.2_f32).color(ink)).into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    let sz = g.size();
    let (r, resp) = ui.allocate_exact_size(vec2((sz.x + 10.0_f32).ceil(), 15.5_f32), Sense::click());
    let hovered = resp.hovered();
    let draw_fill = if hovered {
        p.panel
            .lerp_to_gamma(TEAL, if dark { 0.28_f32 } else { 0.18_f32 })
    } else {
        fill
    };
    let draw_ink = p.ink_on(TEAL, draw_fill);
    ui.painter().rect(
        r,
        CornerRadius::same(7),
        draw_fill,
        Stroke::new(0.8_f32, p.border_for(TEAL)),
        StrokeKind::Inside,
    );
    ui.painter().galley(
        pos2(r.center().x - sz.x * 0.5_f32, r.center().y - sz.y * 0.5_f32),
        g,
        draw_ink,
    );
    resp.on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(format!("Scroll to see {hidden_live} more live personas"))
        .clicked()
}

#[allow(clippy::too_many_arguments)]
fn show_ticker_bar(
    ui: &mut Ui,
    view: &View,
    ordered: &[&PersonaNow],
    state: &mut StreamMonitorState,
    timeline_state: &mut super::super::timeline::State,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    focus: &mut Focus,
    actions: &mut Actions,
    p: theme::Palette,
    dark: bool,
    bg: Color32,
) -> DockOutput {
    let mut output = DockOutput::default();
    let live_n = ordered.iter().filter(|pr| pr.state.is_live()).count();
    let any_live = live_n > 0;
    let time = if state.is_animating(view.model, ui.input(|i| i.time)) {
        ui.input(|i| i.time)
    } else {
        0.0_f64
    };
    let rev_count = scoped_revision_count(view, ledger);
    let latest_rev = latest_scoped_revision(view, ledger);
    let flow_count = scoped_flow_count(view);
    let (raw_log_ev_n, raw_log_err_n) =
        super::super::timeline::raw_log_header_stats(view, timeline_state);
    let hottest_handoff = view.flow.hottest_for_work(view.scope_work);
    let hottest_live = ordered
        .iter()
        .copied()
        .filter(|pr| pr.state.is_live())
        .max_by(|a, b| {
            let a_draft = a.live_reply.is_some()
                || a.live_peer_text.is_some()
                || a.live_reasoning.is_some()
                || a.live_draft.is_some();
            let b_draft = b.live_reply.is_some()
                || b.live_peer_text.is_some()
                || b.live_reasoning.is_some()
                || b.live_draft.is_some();
            let a_bps = state.trace(&a.id).map_or(0.0_f32, |t| t.bytes_per_sec);
            let b_bps = state.trace(&b.id).map_or(0.0_f32, |t| t.bytes_per_sec);
            a_draft
                .cmp(&b_draft)
                .then_with(|| a_bps.total_cmp(&b_bps))
                .then_with(|| a.stream_bytes.cmp(&b.stream_bytes))
        });
    let total_bps = scoped_total_bps(ordered, state);
    let total_stream_bytes: u64 = ordered
        .iter()
        .filter(|pr| pr.state.is_live())
        .map(|pr| pr.stream_bytes)
        .sum();
    let hottest_rate = hottest_live
        .and_then(|pr| state.trace(&pr.id))
        .map(|t| t.bytes_per_sec)
        .filter(|v| v.is_finite() && *v > 0.0_f32)
        .unwrap_or(0.0_f32);
    let total_w = ui.available_width();
    let ultra_tabs = total_w < 680.0_f32;
    let compact_tabs = total_w < 980.0_f32;

    let mut left_open_mode: Option<DockMode> = None;
    let mut left_focus_persona: Option<String> = None;
    let mut left_open_rev: Option<(u64, String)> = None;
    let mut left_inspect_flow: Option<(u64, String)> = None;
    let mut right_size: Option<DockSize> = None;

    egui::Sides::new()
        .height(26.0_f32)
        .spacing(8.0_f32)
        .shrink_left()
        .show(
            ui,
            |ui| {
                ui.set_clip_rect(ui.clip_rect().intersect(ui.max_rect()));
                ui.spacing_mut().item_spacing.x = if ultra_tabs { 4.0_f32 } else { 6.0_f32 };
                paint_live_status_dot(ui, any_live, time, p, bg);

                let live_tab_lbl = if compact_tabs { "Live" } else { "Live & Changes" };
                let flow_tab_lbl = if ultra_tabs {
                    "Flow".to_owned()
                } else if compact_tabs {
                    if flow_count > 0 {
                        format!("Flow ({flow_count})")
                    } else {
                        "Flow".to_owned()
                    }
                } else if flow_count > 0 {
                    format!("Flow & Outputs ({flow_count})")
                } else {
                    "Flow & Outputs".to_owned()
                };
                let delta_tab_lbl = if ultra_tabs {
                    if rev_count > 0 {
                        format!("Δ {rev_count}")
                    } else {
                        "Δ".to_owned()
                    }
                } else if compact_tabs {
                    if rev_count > 0 {
                        format!("Changes ({rev_count})")
                    } else {
                        "Changes".to_owned()
                    }
                } else if rev_count > 0 {
                    format!("Delta Sequence ({rev_count})")
                } else {
                    "Delta Sequence".to_owned()
                };
                let log_tab_lbl = if compact_tabs {
                    if raw_log_ev_n > 0 {
                        format!("Log ({raw_log_ev_n})")
                    } else {
                        "Log".to_owned()
                    }
                } else if raw_log_ev_n > 0 {
                    format!("Raw Log ({raw_log_ev_n})")
                } else {
                    "Raw Log".to_owned()
                };

                // In collapsed Ticker mode, none of the dock body tabs are highlighted active;
                // only `[Ticker]` in the stationary size control is highlighted active.
                if dock_tab_btn(
                    ui,
                    live_tab_lbl,
                    false,
                    if any_live { TEAL } else { p.accent },
                    p,
                    dark,
                    bg,
                )
                .on_hover_text("Open Live & Changes dock")
                .clicked()
                {
                    left_open_mode = Some(DockMode::LiveAndChanges);
                }
                if dock_tab_btn(ui, &flow_tab_lbl, false, p.blue, p, dark, bg)
                    .on_hover_text("Open interactive Signal-Flow Relay & Turn Inspector")
                    .clicked()
                {
                    left_open_mode = Some(DockMode::FlowAndOutputs);
                }
                if dock_tab_btn(ui, &delta_tab_lbl, false, p.amber, p, dark, bg)
                    .on_hover_text("Open visual Delta Sequence filmstrip")
                    .clicked()
                {
                    left_open_mode = Some(DockMode::DeltaSequence);
                }
                if dock_tab_btn(ui, &log_tab_lbl, false, p.muted, p, dark, bg)
                    .on_hover_text("Open Raw Activity Log")
                    .clicked()
                {
                    left_open_mode = Some(DockMode::RawLog);
                }
                if raw_log_err_n > 0 && ui.available_width() >= 48.0_f32 {
                    let err_fill = widgets::dual_wash(p, dark, CORAL);
                    let err_ink = p.ink_on(CORAL, err_fill);
                    let err_lbl = format!("{raw_log_err_n} err");
                    let eg = WidgetText::from(design::mono_bold(&err_lbl, 9.2_f32).color(err_ink))
                        .into_galley(
                            ui,
                            Some(TextWrapMode::Extend),
                            f32::INFINITY,
                            TextStyle::Small,
                        );
                    let esz = eg.size();
                    let (er, eresp) = ui.allocate_exact_size(
                        vec2((esz.x + 10.0_f32).ceil(), 17.0_f32),
                        Sense::click(),
                    );
                    ui.painter().rect(
                        er,
                        CornerRadius::same(6),
                        err_fill,
                        Stroke::new(0.75_f32, widgets::dual_border(p, dark, CORAL)),
                        StrokeKind::Inside,
                    );
                    ui.painter().galley(
                        pos2(er.center().x - esz.x * 0.5_f32, er.center().y - esz.y * 0.5_f32),
                        eg,
                        err_ink,
                    );
                    if eresp
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_text(format!("{raw_log_err_n} errors in Raw Log · Click to inspect"))
                        .clicked()
                    {
                        left_open_mode = Some(DockMode::RawLog);
                    }
                }

                // Vertical divider between tabs and live snippet
                if ui.available_width() < 28.0_f32 {
                    return;
                }
                let (sep_r, _) = ui.allocate_exact_size(vec2(1.0_f32, 14.0_f32), Sense::hover());
                ui.painter().line_segment(
                    [
                        pos2(sep_r.center().x, sep_r.top()),
                        pos2(sep_r.center().x, sep_r.bottom()),
                    ],
                    Stroke::new(1.0_f32, p.hairline),
                );

                let prefer_handoff = hottest_handoff.is_some_and(|hh| {
                    latest_rev.is_none_or(|rev| hh.created >= rev.created)
                });

                if live_n > 0 {
                    let full_agg = if total_bps > 0.0_f32 {
                        format!("{live_n} live · {}", format_rate(total_bps.max(1.0_f32)))
                    } else if total_stream_bytes > 0 {
                        format!("{live_n} live · {}", format_bytes(total_stream_bytes))
                    } else {
                        format!("{live_n} live")
                    };
                    let pill_fill = widgets::dual_wash(p, dark, TEAL);
                    let pill_ink = p.ink_on(TEAL, pill_fill);
                    let mut pill_g =
                        WidgetText::from(design::mono_bold(full_agg, 10.0_f32).color(pill_ink))
                            .into_galley(
                                ui,
                                Some(TextWrapMode::Extend),
                                f32::INFINITY,
                                TextStyle::Small,
                            );
                    let mut pill_w = (pill_g.size().x + 12.0_f32).ceil();
                    if pill_w > ui.available_width() {
                        let short_agg = format!("{live_n} live");
                        pill_g = WidgetText::from(
                            design::mono_bold(short_agg, 10.0_f32).color(pill_ink),
                        )
                        .into_galley(
                            ui,
                            Some(TextWrapMode::Extend),
                            f32::INFINITY,
                            TextStyle::Small,
                        );
                        pill_w = (pill_g.size().x + 10.0_f32).ceil();
                    }
                    if ui.available_width() >= pill_w {
                        let psz = pill_g.size();
                        let (pr, presp) =
                            ui.allocate_exact_size(vec2(pill_w, 19.0_f32), Sense::click());
                        ui.painter().rect(
                            pr,
                            CornerRadius::same(7),
                            pill_fill,
                            Stroke::new(0.8_f32, p.border_for(TEAL)),
                            StrokeKind::Inside,
                        );
                        ui.painter().galley(
                            pos2(
                                pr.center().x - psz.x * 0.5_f32,
                                pr.center().y - psz.y * 0.5_f32,
                            ),
                            pill_g,
                            pill_ink,
                        );
                        let tip = if total_bps > 0.0_f32 {
                            format!(
                                "{live_n} live personas streaming · {} aggregate\nClick to open Live & Changes dock",
                                format_rate(total_bps.max(1.0_f32))
                            )
                        } else {
                            format!(
                                "{live_n} live personas active\nClick to open Live & Changes dock"
                            )
                        };
                        if presp
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .on_hover_text(tip)
                            .clicked()
                        {
                            left_open_mode = Some(DockMode::LiveAndChanges);
                        }
                    }
                }

                if let Some(person) = hottest_live.filter(|_| ui.available_width() >= 48.0_f32) {
                    let hue = view.color(&person.id);
                    let ink = p.ink_on(hue, bg);
                    if ui.available_width() >= 96.0_f32 {
                        paint_micro_cadence_spark(
                            ui,
                            state.trace(&person.id),
                            person,
                            hue,
                            time,
                            p,
                            dark,
                        );
                    } else {
                        let (dot_r, _) =
                            ui.allocate_exact_size(vec2(6.0_f32, 6.0_f32), Sense::hover());
                        ui.painter().circle_filled(dot_r.center(), 3.0_f32, ink);
                    }

                    let name_resp = ui
                        .add(
                            egui::Label::new(
                                design::semibold(&person.label, 11.5_f32).color(ink),
                            )
                            .extend()
                            .selectable(false),
                        )
                        .interact(Sense::click())
                        .on_hover_cursor(CursorIcon::PointingHand);
                    if name_resp.clicked() {
                        left_focus_persona = Some(person.id.clone());
                        left_open_mode = Some(DockMode::LiveAndChanges);
                    }

                    let active_text = person
                        .live_reply
                        .as_deref()
                        .or(person.live_peer_text.as_deref())
                        .or(person.live_reasoning.as_deref())
                        .or(person.live_draft.as_deref())
                        .filter(|s| !s.trim().is_empty());
                    let snippet_text = if let Some(draft) = active_text {
                        live_tail_one_line(draft, 240)
                    } else if let Some((chip_txt, _)) = format_tool_activity_chip(person, 240) {
                        strip_workspace_prefixes(&chip_txt, view.root)
                    } else if !person.doing.trim().is_empty() {
                        sanitize_plain_single_line_preview(&strip_workspace_prefixes(
                            person.doing.trim(),
                            view.root,
                        ))
                    } else {
                        person.state.label().to_owned()
                    };
                    let is_streaming_draft = active_text.is_some();
                    let snip_resp = if is_streaming_draft {
                        let mut job = egui::text::LayoutJob::default();
                        job.append(
                            &snippet_text,
                            0.0_f32,
                            egui::TextFormat {
                                font_id: FontId::proportional(11.5_f32),
                                color: p.text,
                                ..Default::default()
                            },
                        );
                        job.append(
                            " ▍",
                            0.0_f32,
                            egui::TextFormat {
                                font_id: FontId::monospace(11.5_f32),
                                color: phosphor_caret_color(hue, time, p),
                                ..Default::default()
                            },
                        );
                        ui.add(egui::Label::new(job).truncate().selectable(false))
                    } else {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&snippet_text).size(11.5_f32).color(p.text),
                            )
                            .truncate()
                            .selectable(false),
                        )
                    }
                    .interact(Sense::click())
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text("Click to focus persona & open Live Dock");
                    if snip_resp.clicked() {
                        left_focus_persona = Some(person.id.clone());
                        left_open_mode = Some(DockMode::LiveAndChanges);
                    }

                    if live_n > 1 && hottest_rate > 0.0_f32 {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format_rate(hottest_rate.max(1.0_f32)))
                                    .monospace()
                                    .size(9.5_f32)
                                    .color(p.ink_on(TEAL, bg)),
                            )
                            .extend()
                            .selectable(false),
                        );
                    } else if live_n > 1 && person.stream_bytes > 0 {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format_bytes(person.stream_bytes))
                                    .monospace()
                                    .size(9.5_f32)
                                    .color(p.ink_on(TEAL, bg)),
                            )
                            .extend()
                            .selectable(false),
                        );
                    }
                } else if prefer_handoff {
                    if let Some(hh) = hottest_handoff {
                        let from_lbl = actor_display_name(view, &hh.from, false);
                        let to_lbl = if hh.to == "*" {
                            "Everyone".to_owned()
                        } else {
                            actor_display_name(view, &hh.to, false)
                        };
                        let from_hue = actor_tone(view, &hh.from, false, p);
                        let (dot_r, _) =
                            ui.allocate_exact_size(vec2(6.0_f32, 6.0_f32), Sense::hover());
                        ui.painter()
                            .circle_filled(dot_r.center(), 2.8_f32, p.ink_on(from_hue, bg));
                        let route_txt = format!("{from_lbl} → {to_lbl}");
                        let clean_snip = sanitize_plain_single_line_preview(
                            &strip_workspace_prefixes(&hh.snippet, view.root),
                        );
                        let ts_prefix = if hh.created > 0 {
                            format!("{} · ", clock(hh.created))
                        } else {
                            String::new()
                        };
                        let body_txt = format!("· {ts_prefix}{clean_snip}");
                        let r1 = ui
                            .add(
                                egui::Label::new(
                                    design::semibold(&route_txt, 11.0_f32)
                                        .color(p.ink_on(p.blue, bg)),
                                )
                                .extend()
                                .selectable(false),
                            )
                            .interact(Sense::click())
                            .on_hover_cursor(CursorIcon::PointingHand);
                        let r2 = ui
                            .add(
                                egui::Label::new(
                                    RichText::new(&body_txt).size(11.0_f32).color(p.text),
                                )
                                .truncate()
                                .selectable(false),
                            )
                            .interact(Sense::click())
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .on_hover_ui(|ui| {
                                ui.label(format!(
                                    "{route_txt} ({})\n{}\nClick to inspect in Flow & Outputs",
                                    hh.kind_badge, clean_snip
                                ));
                            });
                        if r1.clicked() || r2.clicked() {
                            left_inspect_flow = Some((hh.relay_id, hh.from.clone()));
                        }
                    }
                } else if let Some(rev) = latest_rev {
                    let delta = delta_service.get_or_request(rev.delta_key(), Priority::Visible);
                    let persona_hue = if rev.persona_id.is_empty() {
                        p.accent
                    } else {
                        view.color(&rev.persona_id)
                    };
                    let badge_clicked = if is_visual_delta(delta.as_deref()) {
                        let (thumb_r, thumb_resp) =
                            ui.allocate_exact_size(vec2(30.0_f32, 18.0_f32), Sense::click());
                        delta::ui::paint_delta_mini_thumb(
                            ui,
                            thumb_r,
                            rev,
                            delta.as_deref(),
                            delta_service,
                            persona_hue,
                            p,
                            dark,
                        );
                        thumb_resp
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .clicked()
                    } else {
                        let (fmt_tag, fmt_tone) = short_format_badge(&rev.current.path);
                        let pill_fill = widgets::dual_wash(p, dark, fmt_tone);
                        let pill_ink = p.ink_on(fmt_tone, pill_fill);
                        let pill_g =
                            WidgetText::from(design::mono_bold(&fmt_tag, 9.2_f32).color(pill_ink))
                                .into_galley(
                                    ui,
                                    Some(TextWrapMode::Extend),
                                    f32::INFINITY,
                                    TextStyle::Small,
                                );
                        let psz = pill_g.size();
                        let (pr, presp) = ui.allocate_exact_size(
                            vec2((psz.x + 10.0_f32).ceil().max(24.0_f32), 18.0_f32),
                            Sense::click(),
                        );
                        ui.painter().rect(
                            pr,
                            CornerRadius::same(4),
                            pill_fill,
                            Stroke::new(0.75_f32, widgets::dual_border(p, dark, fmt_tone)),
                            StrokeKind::Inside,
                        );
                        ui.painter().galley(
                            pos2(pr.center().x - psz.x * 0.5_f32, pr.center().y - psz.y * 0.5_f32),
                            pill_g,
                            pill_ink,
                        );
                        presp.on_hover_cursor(CursorIcon::PointingHand).clicked()
                    };
                    let headline = sanitize_plain_single_line_preview(&strip_workspace_prefixes(
                        &revision_headline_text(rev, delta.as_deref()),
                        view.root,
                    ));
                    let badge = rev.rev_badge();
                    let short_name = elide_filename_middle_chars(rev.short_name(), 28);
                    let ts_prefix = if rev.created > 0 {
                        format!("{} · ", clock(rev.created))
                    } else {
                        String::new()
                    };
                    let label_txt = format!("{short_name} {badge} · {ts_prefix}{headline}");
                    let lbl_resp = ui
                        .add(
                            egui::Label::new(
                                RichText::new(&label_txt).size(11.5_f32).color(p.text),
                            )
                            .truncate()
                            .selectable(false),
                        )
                        .interact(Sense::click())
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .on_hover_ui(|ui| {
                            ui.label(format!(
                                "{} ({badge})\n{headline}\nClick to open visual diff on Stage Canvas",
                                rev.current.path
                            ));
                        });
                    if badge_clicked || lbl_resp.clicked() {
                        left_open_rev = Some((rev.id, rev.persona_id.clone()));
                    }
                } else {
                    let quiet_txt = if ordered.len() == 1 {
                        "1 mind · quiet".to_owned()
                    } else {
                        format!("{} minds · quiet", ordered.len())
                    };
                    ui.add(
                        egui::Label::new(
                            RichText::new(quiet_txt)
                                .monospace()
                                .size(10.0_f32)
                                .color(p.muted),
                        )
                        .truncate()
                        .selectable(false),
                    );
                }
            },
            |ui| {
                ui.spacing_mut().item_spacing.x = 4.0_f32;
                if let Some(sz) =
                    paint_dock_size_segmented_rtl(ui, DockSize::Ticker, any_live, p, dark)
                {
                    right_size = Some(sz);
                }
            },
        );

    if let Some(pid) = left_focus_persona {
        *focus = Focus::Persona(pid);
    }
    if let Some((relay_id, pid)) = left_inspect_flow {
        if !pid.is_empty() && view.model.persona(&pid).is_some() {
            *focus = Focus::Persona(pid);
        }
        actions.push(Action::InspectFlowRelay {
            relay_id,
            expand: false,
        });
    }
    if let Some((rev_id, pid)) = left_open_rev {
        if !pid.is_empty() {
            *focus = Focus::Persona(pid);
        }
        state.selected_delta_rev = Some(rev_id);
        output.select_revision = Some(rev_id);
        output.open_delta_on_stage = Some(rev_id);
    }
    if let Some(mode) = left_open_mode {
        state.mode = mode;
        state.set_size(DockSize::Docked);
    }
    if let Some(sz) = right_size {
        state.set_size(sz);
    }
    output
}

#[allow(clippy::too_many_arguments)]
fn show_live_dock_body(
    ui: &mut Ui,
    in_central_panel: bool,
    view: &View,
    ordered: &[&PersonaNow],
    state: &mut StreamMonitorState,
    timeline_state: &mut super::super::timeline::State,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    selected_rev_id: Option<u64>,
    focus: &mut Focus,
    actions: &mut Actions,
    p: theme::Palette,
    dark: bool,
    bg: Color32,
) -> DockOutput {
    let mut output = DockOutput::default();
    let model = view.model;
    let live_n = ordered.iter().filter(|pr| pr.state.is_live()).count();
    let any_live = live_n > 0;
    let total_bps = scoped_total_bps(ordered, state);
    let now_unix = frame_unix_secs(ui.ctx());
    let time = if state.is_animating(model, ui.input(|i| i.time)) {
        ui.input(|i| i.time)
    } else {
        0.0_f64
    };
    let scoped_rev_count = scoped_revision_count(view, ledger);
    let scoped_flow_n = scoped_flow_count(view);

    // Build DeltaSequence persona filter items ONLY when in DeltaSequence (O(1) when unscoped!).
    let delta_persona_items: Vec<(String, String, usize)> =
        if state.mode == DockMode::DeltaSequence {
            match view.scope_work {
                None => ledger
                    .persona_counts
                    .iter()
                    .filter(|(pid, cnt)| !pid.is_empty() && *cnt > 0)
                    .map(|(pid, cnt)| (pid.clone(), model.label(pid).to_owned(), *cnt))
                    .collect(),
                Some(wid) => {
                    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
                    for &idx in ledger.work_revision_indices(wid) {
                        if let Some(rev) = ledger.revisions.get(idx) {
                            if !rev.persona_id.is_empty() {
                                *counts.entry(rev.persona_id.as_str()).or_insert(0) += 1;
                            }
                        }
                    }
                    counts
                        .into_iter()
                        .map(|(pid, cnt)| (pid.to_owned(), model.label(pid).to_owned(), cnt))
                        .collect()
                }
            }
        } else {
            Vec::new()
        };

    // Header bar (26px fixed height).
    // Lay out right-side controls FIRST in `Layout::right_to_left`, then strictly
    // clip left-side tabs & status inside the guaranteed remaining `left_w` so left
    // tabs and right buttons can NEVER overlap even on narrow viewports (`780×560`).
    let hdr_bar_w = ui.available_width().max(200.0_f32);
    let hdr_bar_h = 24.0_f32;
    let mut inline_persona_chips = false;

    let mut next_mode: Option<DockMode> = None;
    let mut next_size: Option<DockSize> = None;
    let mut next_persona_filter: Option<Option<String>> = None;
    let mut toggle_live_only = false;
    let mut toggle_delta_order = false;
    let mut toggle_flow_order = false;
    let mut toggle_flow_follow = false;

    ui.allocate_ui_with_layout(
        vec2(hdr_bar_w, hdr_bar_h),
        egui::Layout::right_to_left(Align::Center),
        |ui| {
            ui.set_width(hdr_bar_w);
            ui.set_min_height(hdr_bar_h);
            ui.set_max_height(hdr_bar_h);
            ui.spacing_mut().item_spacing.x = 4.0_f32;

            let current_sz = if in_central_panel {
                DockSize::Expanded
            } else {
                DockSize::Docked
            };
            if let Some(sz) = paint_dock_size_segmented_rtl(ui, current_sz, any_live, p, dark) {
                next_size = Some(sz);
            }

            // Secondary mode filter/order pills only when the bar has enough breathing room.
            if hdr_bar_w >= 620.0_f32 {
                if state.mode == DockMode::LiveAndChanges
                    && live_n > 0
                    && live_n < ordered.len()
                {
                    let filter_lbl = if state.filter_live_only {
                        format!("Live ({live_n})")
                    } else {
                        format!("All ({})", ordered.len())
                    };
                    if theater_pill_btn(
                        ui,
                        &filter_lbl,
                        state.filter_live_only,
                        TEAL,
                        p,
                        dark,
                    )
                    .on_hover_text("Toggle between actively working personas and all")
                    .clicked()
                    {
                        toggle_live_only = true;
                    }
                } else if state.mode == DockMode::FlowAndOutputs {
                    if scoped_flow_n > 1 {
                        let order_lbl = if state.flow_newest_first {
                            "Newest ▾"
                        } else {
                            "Chrono →"
                        };
                        if theater_pill_btn(ui, order_lbl, false, p.blue, p, dark)
                            .on_hover_text(
                                "Switch between chronological baton order and newest-first",
                            )
                            .clicked()
                        {
                            toggle_flow_order = true;
                        }
                    }
                    if scoped_flow_n > 0
                        && hdr_bar_w >= 760.0_f32
                        && theater_pill_btn(
                            ui,
                            "Follow live",
                            state.flow_follow_live,
                            TEAL,
                            p,
                            dark,
                        )
                        .on_hover_text("Auto-follow the newest command or handoff")
                        .clicked()
                    {
                        toggle_flow_follow = true;
                    }
                } else if state.mode == DockMode::DeltaSequence && scoped_rev_count > 1 {
                    let order_lbl = if state.delta_newest_first {
                        "Newest ▾"
                    } else {
                        "Chrono ▴"
                    };
                    if theater_pill_btn(ui, order_lbl, false, p.amber, p, dark)
                        .on_hover_text("Switch between newest-first and chronological order")
                        .clicked()
                    {
                        toggle_delta_order = true;
                    }
                }
            }

            // Left-side mode tabs & status readout strictly bounded to guaranteed remaining width.
            let left_w = (ui.available_width() - 6.0_f32).max(0.0_f32);
            if left_w > 24.0_f32 {
                ui.allocate_ui_with_layout(
                    vec2(left_w, hdr_bar_h),
                    egui::Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.set_width(left_w);
                        ui.set_min_height(hdr_bar_h);
                        ui.set_max_height(hdr_bar_h);
                        ui.set_clip_rect(ui.clip_rect().intersect(ui.max_rect()));

                        let ultra_tabs = left_w < 315.0_f32;
                        let compact_tabs = left_w < 485.0_f32;
                        ui.spacing_mut().item_spacing.x =
                            if ultra_tabs { 3.5_f32 } else { 5.5_f32 };

                        paint_live_status_dot(ui, any_live, time, p, bg);

                        // Segmented mode tabs across 3 clean width tiers
                        let live_lbl = if compact_tabs {
                            "Live"
                        } else {
                            "Live & Changes"
                        };
                        let flow_lbl = if ultra_tabs {
                            "Flow".to_owned()
                        } else if compact_tabs {
                            if scoped_flow_n > 0 {
                                format!("Flow ({scoped_flow_n})")
                            } else {
                                "Flow".to_owned()
                            }
                        } else if scoped_flow_n > 0 {
                            format!("Flow & Outputs ({scoped_flow_n})")
                        } else {
                            "Flow & Outputs".to_owned()
                        };
                        let delta_lbl = if ultra_tabs {
                            if scoped_rev_count > 0 {
                                format!("Δ {scoped_rev_count}")
                            } else {
                                "Δ".to_owned()
                            }
                        } else if compact_tabs {
                            if scoped_rev_count > 0 {
                                format!("Changes ({scoped_rev_count})")
                            } else {
                                "Changes".to_owned()
                            }
                        } else if scoped_rev_count > 0 {
                            format!("Delta Sequence ({scoped_rev_count})")
                        } else {
                            "Delta Sequence".to_owned()
                        };
                        let (raw_log_ev_n, raw_log_err_n) =
                            super::super::timeline::raw_log_header_stats(view, timeline_state);
                        let log_lbl = if ultra_tabs || compact_tabs {
                            if raw_log_ev_n > 0 {
                                format!("Log ({raw_log_ev_n})")
                            } else {
                                "Log".to_owned()
                            }
                        } else if raw_log_ev_n > 0 {
                            format!("Raw Log ({raw_log_ev_n})")
                        } else {
                            "Raw Log".to_owned()
                        };

                        if dock_tab_btn(
                            ui,
                            live_lbl,
                            state.mode == DockMode::LiveAndChanges,
                            if any_live { TEAL } else { p.accent },
                            p,
                            dark,
                            bg,
                        )
                        .on_hover_text("Live & Changes")
                        .clicked()
                        {
                            next_mode = Some(DockMode::LiveAndChanges);
                        }
                        if dock_tab_btn(
                            ui,
                            &flow_lbl,
                            state.mode == DockMode::FlowAndOutputs,
                            p.blue,
                            p,
                            dark,
                            bg,
                        )
                        .on_hover_text(
                            "Visual signal-flow relays, passing chains & full command output inspector",
                        )
                        .clicked()
                        {
                            next_mode = Some(DockMode::FlowAndOutputs);
                        }
                        if dock_tab_btn(
                            ui,
                            &delta_lbl,
                            state.mode == DockMode::DeltaSequence,
                            p.amber,
                            p,
                            dark,
                            bg,
                        )
                        .on_hover_text("Visual Delta Sequence filmstrip")
                        .clicked()
                        {
                            next_mode = Some(DockMode::DeltaSequence);
                        }
                        if dock_tab_btn(
                            ui,
                            &log_lbl,
                            state.mode == DockMode::RawLog,
                            if raw_log_err_n > 0 && state.mode == DockMode::RawLog {
                                CORAL
                            } else {
                                p.muted
                            },
                            p,
                            dark,
                            bg,
                        )
                        .on_hover_text("Raw Activity Log")
                        .clicked()
                        {
                            next_mode = Some(DockMode::RawLog);
                        }

                        // Live throughput / flow / error meta readout (zero duplicate counts or boss jargon!)
                        let meta_min_w = if live_n > 0 { 76.0_f32 } else { 96.0_f32 };
                        if ui.available_width() >= meta_min_w {
                            let status_meta_opt: Option<(String, Color32)> =
                                if live_n > 0 && total_bps > 0.0_f32 {
                                    Some((
                                        format!(
                                            "{live_n} live · {}",
                                            format_rate(total_bps.max(1.0_f32))
                                        ),
                                        p.ink_on(TEAL, bg),
                                    ))
                                } else if live_n > 0 {
                                    Some((format!("{live_n} live"), p.ink_on(TEAL, bg)))
                                } else if state.mode == DockMode::FlowAndOutputs {
                                    let ops_n = view.flow.total_commands;
                                    let txt = if ops_n > 0 {
                                        format!(
                                            "{scoped_flow_n} {} · {ops_n} {}",
                                            if scoped_flow_n == 1 { "exchange" } else { "exchanges" },
                                            if ops_n == 1 { "op" } else { "ops" }
                                        )
                                    } else {
                                        format!(
                                            "{scoped_flow_n} {}",
                                            if scoped_flow_n == 1 { "exchange" } else { "exchanges" }
                                        )
                                    };
                                    Some((txt, p.ink_on(p.blue, bg)))
                                } else if state.mode == DockMode::RawLog {
                                    (raw_log_err_n > 0).then(|| {
                                        let err_word =
                                            if raw_log_err_n == 1 { "error" } else { "errors" };
                                        (
                                            format!("{raw_log_err_n} {err_word}"),
                                            p.ink_on(CORAL, bg),
                                        )
                                    })
                                } else if state.mode == DockMode::LiveAndChanges {
                                    None
                                } else if ordered.len() == 1 {
                                    Some(("1 mind · quiet".to_owned(), p.muted))
                                } else {
                                    Some((format!("{} minds · quiet", ordered.len()), p.muted))
                                };
                            if let Some((status_meta, status_col)) = status_meta_opt {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(status_meta)
                                            .monospace()
                                            .size(10.0_f32)
                                            .color(status_col),
                                    )
                                    .truncate()
                                    .selectable(false),
                                );
                            }
                        }

                        // Inline persona filter chips when wide in DeltaSequence
                        if state.mode == DockMode::DeltaSequence
                            && !delta_persona_items.is_empty()
                            && ui.available_width() >= 250.0_f32
                            && delta_persona_items.len() <= 5
                        {
                            inline_persona_chips = true;
                            let (sep_r, _) =
                                ui.allocate_exact_size(vec2(1.0_f32, 13.0_f32), Sense::hover());
                            ui.painter().line_segment(
                                [
                                    pos2(sep_r.center().x, sep_r.top()),
                                    pos2(sep_r.center().x, sep_r.bottom()),
                                ],
                                Stroke::new(1.0_f32, p.hairline),
                            );
                            if let Some(pick) = paint_persona_filter_chips(
                                ui,
                                view,
                                state.persona_filter.as_deref(),
                                scoped_rev_count,
                                &delta_persona_items,
                                false,
                                true,
                                p,
                                dark,
                            ) {
                                next_persona_filter = Some(pick);
                            }
                        }
                    },
                );
            }
        },
    );

    if let Some(m) = next_mode {
        state.mode = m;
    }
    if let Some(sz) = next_size {
        state.set_size(sz);
    }
    if let Some(pf) = next_persona_filter {
        state.persona_filter = pf;
    }
    if toggle_live_only {
        state.filter_live_only = !state.filter_live_only;
    }
    if toggle_delta_order {
        state.delta_newest_first = !state.delta_newest_first;
    }
    if toggle_flow_order {
        state.flow_newest_first = !state.flow_newest_first;
        state.last_scrolled_flow_id = None;
    }
    if toggle_flow_follow {
        state.flow_follow_live = !state.flow_follow_live;
        if state.flow_follow_live {
            state.last_scrolled_flow_id = None;
        }
    }

    // Secondary persona filter strip when in DeltaSequence and chips didn't fit inline
    if state.mode == DockMode::DeltaSequence
        && !inline_persona_chips
        && !delta_persona_items.is_empty()
    {
        ui.add_space(4.0_f32);
        let mut strip_pick: Option<Option<String>> = None;
        egui::ScrollArea::horizontal()
            .id_salt("stage-delta-persona-filter-scroll")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.set_min_height(20.0_f32);
                    ui.set_max_height(20.0_f32);
                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                    strip_pick = paint_persona_filter_chips(
                        ui,
                        view,
                        state.persona_filter.as_deref(),
                        scoped_rev_count,
                        &delta_persona_items,
                        hdr_bar_w < 780.0_f32,
                        true,
                        p,
                        dark,
                    );
                });
            });
        if let Some(pf) = strip_pick {
            state.persona_filter = pf;
        }
    }

    ui.add_space(3.0_f32);

    match state.mode {
        DockMode::LiveAndChanges => {
            show_mode_live_and_changes(
                ui,
                in_central_panel,
                view,
                state,
                ordered,
                scoped_rev_count,
                ledger,
                delta_service,
                selected_rev_id,
                time,
                now_unix,
                focus,
                actions,
                &mut output,
                p,
                dark,
                bg,
            );
        }
        DockMode::FlowAndOutputs => {
            show_mode_flow_and_outputs(
                ui,
                in_central_panel,
                view,
                state,
                ledger,
                focus,
                actions,
                &mut output,
                p,
                dark,
            );
        }
        DockMode::DeltaSequence => {
            show_mode_delta_sequence(
                ui,
                in_central_panel,
                view,
                state,
                ledger,
                delta_service,
                selected_rev_id,
                focus,
                &mut output,
                p,
                dark,
            );
        }
        DockMode::RawLog => {
            super::super::timeline::show_embedded(ui, view, timeline_state, focus, actions);
        }
    }

    output
}

fn paint_live_status_dot(ui: &mut Ui, any_live: bool, time: f64, p: theme::Palette, bg: Color32) {
    if !any_live {
        return;
    }
    let breath = if time > 0.0_f64 {
        0.45_f32 + 0.55_f32 * (((time * 3.2_f64).sin() as f32) * 0.5_f32 + 0.5_f32)
    } else {
        0.85_f32
    };
    let dot_col = p.ink_on(TEAL, bg).gamma_multiply(breath);
    let (dot_r, resp) = ui.allocate_exact_size(vec2(8.0_f32, 8.0_f32), Sense::hover());
    ui.painter()
        .circle_filled(dot_r.center(), 4.2_f32, dot_col.gamma_multiply(0.24_f32));
    ui.painter().circle_filled(dot_r.center(), 2.6_f32, dot_col);
    resp.on_hover_text("Live activity in progress");
}

fn dock_tab_btn(
    ui: &mut Ui,
    label: &str,
    active: bool,
    tone: Color32,
    p: theme::Palette,
    dark: bool,
    bg: Color32,
) -> egui::Response {
    let fill = if active {
        p.panel
            .lerp_to_gamma(tone, if dark { 0.22_f32 } else { 0.13_f32 })
    } else {
        bg.lerp_to_gamma(p.field, 0.72_f32)
    };
    let ink = if active {
        p.ink_on(tone, fill)
    } else {
        p.muted
    };
    let stroke = if active {
        Stroke::new(1.0_f32, p.border_for(tone))
    } else {
        Stroke::new(0.75_f32, p.hairline)
    };
    let rt = if active {
        design::semibold(label, 11.5_f32).color(ink)
    } else {
        design::medium(label, 11.5_f32).color(ink)
    };
    ui.add(
        egui::Button::new(rt)
            .small()
            .fill(fill)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(7))
            .min_size(vec2(0.0_f32, 22.0_f32))
            .wrap_mode(TextWrapMode::Extend),
    )
    .on_hover_cursor(CursorIcon::PointingHand)
}

fn paint_header_overflow_nav_pill(
    ui: &mut Ui,
    label: &str,
    tone: Color32,
    tip: &str,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let fill = widgets::dual_wash(p, dark, tone);
    let ink = p.ink_on(tone, fill);
    let g = WidgetText::from(design::mono_bold(label, 9.2_f32).color(ink)).into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    let sz = g.size();
    let (r, resp) =
        ui.allocate_exact_size(vec2((sz.x + 10.0_f32).ceil(), 16.0_f32), Sense::click());
    let hovered = resp.hovered();
    let draw_fill = if hovered {
        p.panel
            .lerp_to_gamma(tone, if dark { 0.28_f32 } else { 0.18_f32 })
    } else {
        fill
    };
    let draw_ink = p.ink_on(tone, draw_fill);
    ui.painter().rect(
        r,
        CornerRadius::same(7),
        draw_fill,
        Stroke::new(0.8_f32, p.border_for(tone)),
        StrokeKind::Inside,
    );
    ui.painter().galley(
        pos2(r.center().x - sz.x * 0.5_f32, r.center().y - sz.y * 0.5_f32),
        g,
        draw_ink,
    );
    resp.on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tip)
        .clicked()
}

#[derive(Clone, Copy, Debug)]
pub(super) struct WholeCardWindow {
    pub start_idx: usize,
    pub visible_count: usize,
    pub hidden_left: usize,
    pub hidden_right: usize,
    pub card_w: f32,
    pub left_rail_reserved: f32,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct WholeCardWindowSpec {
    pub total: usize,
    pub avail_w: f32,
    pub desired_start: usize,
    pub anchor_to_end: bool,
    pub min_card_w: f32,
    pub max_card_w: f32,
    pub gap: f32,
    pub edge_pad_x: f32,
    pub left_rail_w: f32,
    pub right_rail_w: f32,
}

/// Compute an exact integer whole-card window that reserves non-overlapping width for
/// left/right overflow controls (when needed) and sizes ONLY whole cards that fit 100%
/// unclipped inside the remaining width.
pub(super) fn solve_whole_card_window(spec: WholeCardWindowSpec) -> WholeCardWindow {
    if spec.total == 0 {
        return WholeCardWindow {
            start_idx: 0,
            visible_count: 0,
            hidden_left: 0,
            hidden_right: 0,
            card_w: 0.0_f32,
            left_rail_reserved: 0.0_f32,
        };
    }
    let gap = spec.gap.max(0.0_f32);
    let min_w = spec.min_card_w.max(1.0_f32);
    let full_inner_w = (spec.avail_w - spec.edge_pad_x * 2.0_f32).max(1.0_f32);
    let fit_count = |cards_w: f32| -> usize {
        (((cards_w + gap) / (min_w + gap)).floor() as usize)
            .max(1)
            .min(spec.total)
    };

    let fit_all = fit_count(full_inner_w);
    if spec.total <= fit_all {
        let vis = spec.total;
        let raw_w = ((full_inner_w - gap * vis.saturating_sub(1) as f32) / vis as f32).floor();
        let card_w = raw_w
            .clamp(min_w.min(full_inner_w), spec.max_card_w.max(min_w))
            .min(full_inner_w)
            .max(1.0_f32);
        return WholeCardWindow {
            start_idx: 0,
            visible_count: vis,
            hidden_left: 0,
            hidden_right: 0,
            card_w,
            left_rail_reserved: 0.0_f32,
        };
    }

    let left_r = spec.left_rail_w.max(0.0_f32);
    let right_r = spec.right_rail_w.max(0.0_f32);
    let cards_w_left_only = (full_inner_w - left_r).max(1.0_f32);
    let vis_left_only = fit_count(cards_w_left_only);
    let max_start = spec.total.saturating_sub(vis_left_only);

    let (start_idx, vis, cards_w, left_rail_reserved) =
        if spec.anchor_to_end || spec.desired_start >= max_start {
            (max_start, vis_left_only, cards_w_left_only, left_r)
        } else if spec.desired_start == 0 {
            let cards_w_right_only = (full_inner_w - right_r).max(1.0_f32);
            let vis_right_only = fit_count(cards_w_right_only);
            (0, vis_right_only, cards_w_right_only, 0.0_f32)
        } else {
            let cards_w_both = (full_inner_w - left_r - right_r).max(1.0_f32);
            let vis_both = fit_count(cards_w_both);
            (spec.desired_start, vis_both, cards_w_both, left_r)
        };

    let raw_w = ((cards_w - gap * vis.saturating_sub(1) as f32) / vis as f32).floor();
    let card_w = raw_w.clamp(1.0_f32, cards_w.max(1.0_f32));
    let hidden_left = start_idx;
    let hidden_right = spec.total.saturating_sub(start_idx.saturating_add(vis));
    WholeCardWindow {
        start_idx,
        visible_count: vis,
        hidden_left,
        hidden_right,
        card_w,
        left_rail_reserved: if hidden_left > 0 {
            left_rail_reserved
        } else {
            0.0_f32
        },
    }
}

pub(super) fn measure_edge_stepper_rail_w(
    ui: &Ui,
    max_count: usize,
    is_left: bool,
    compact: bool,
) -> f32 {
    let primary = if is_left {
        format!("‹ +{max_count}")
    } else {
        format!("+{max_count} ›")
    };
    let pg = WidgetText::from(design::mono_bold(
        &primary,
        if compact { 9.5_f32 } else { 10.2_f32 },
    ))
    .into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    let mut w = pg.size().x;
    if !compact {
        let sub = if is_left { "prev" } else { "more" };
        let sg = WidgetText::from(RichText::new(sub).monospace().size(9.2_f32)).into_galley(
            ui,
            Some(TextWrapMode::Extend),
            f32::INFINITY,
            TextStyle::Small,
        );
        w = w.max(sg.size().x);
    }
    (w + if compact { 10.0_f32 } else { 14.0_f32 })
        .ceil()
        .max(if compact { 42.0_f32 } else { 58.0_f32 })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn paint_edge_stepper_rail(
    ui: &mut Ui,
    rect: Rect,
    is_left: bool,
    hidden_count: usize,
    compact: bool,
    tone: Color32,
    id: egui::Id,
    tip: &str,
    p: theme::Palette,
    dark: bool,
) -> bool {
    let resp = ui
        .interact(rect, id, Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tip);
    let hovered = resp.hovered();
    let raw_fill = p.panel.lerp_to_gamma(
        tone,
        if hovered {
            if dark { 0.24_f32 } else { 0.15_f32 }
        } else if dark {
            0.11_f32
        } else {
            0.06_f32
        },
    );
    let fill = Color32::from_rgb(raw_fill.r(), raw_fill.g(), raw_fill.b());
    let ink = p.ink_on(tone, fill);
    let border = if hovered {
        ink.gamma_multiply(0.85_f32)
    } else {
        widgets::dual_border(p, dark, tone)
    };
    let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(rect));
    painter.rect(
        rect,
        CornerRadius::same(9),
        fill,
        Stroke::new(if hovered { 1.15_f32 } else { 0.9_f32 }, border),
        StrokeKind::Inside,
    );
    let primary = if is_left {
        format!("‹ +{hidden_count}")
    } else {
        format!("+{hidden_count} ›")
    };
    let pg = WidgetText::from(
        design::mono_bold(&primary, if compact { 9.5_f32 } else { 10.2_f32 }).color(ink),
    )
    .into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    let psz = pg.size();
    if !compact && rect.height() >= 48.0_f32 {
        let sub = if is_left { "prev" } else { "more" };
        let sub_col = ink.gamma_multiply(0.82_f32);
        let sg = WidgetText::from(RichText::new(sub).monospace().size(9.2_f32).color(sub_col))
            .into_galley(
                ui,
                Some(TextWrapMode::Extend),
                f32::INFINITY,
                TextStyle::Small,
            );
        let ssz = sg.size();
        let total_h = psz.y + 2.0_f32 + ssz.y;
        let top_y = rect.center().y - total_h * 0.5_f32;
        painter.galley(pos2(rect.center().x - psz.x * 0.5_f32, top_y), pg, ink);
        painter.galley(
            pos2(rect.center().x - ssz.x * 0.5_f32, top_y + psz.y + 2.0_f32),
            sg,
            sub_col,
        );
    } else {
        painter.galley(
            pos2(
                rect.center().x - psz.x * 0.5_f32,
                rect.center().y - psz.y * 0.5_f32,
            ),
            pg,
            ink,
        );
    }
    resp.clicked()
}

fn compute_hwheel_step(prev_acc: f32, dx: f32, can_left: bool, can_right: bool) -> (isize, f32) {
    const STEP_PX: f32 = 36.0_f32;
    const MAX_STEP: f32 = 1024.0_f32;
    let clean_prev = if prev_acc.is_finite() {
        prev_acc
    } else {
        0.0_f32
    };
    if !dx.is_finite() || dx.abs() < 0.1_f32 {
        return (0, clean_prev);
    }
    let raw_acc = clean_prev - dx;
    if !raw_acc.is_finite() {
        return (0, 0.0_f32);
    }
    let raw_steps = (raw_acc / STEP_PX).trunc();
    let step = if !raw_steps.is_finite() {
        0
    } else {
        raw_steps.clamp(-MAX_STEP, MAX_STEP) as isize
    };
    let mut acc = raw_acc % STEP_PX;
    if !acc.is_finite() || (!can_right && acc > 0.0_f32) || (!can_left && acc < 0.0_f32) {
        acc = 0.0_f32;
    }
    (step, acc)
}

pub(super) fn consume_hwheel_card_step(
    ui: &Ui,
    strip_rect: Rect,
    acc_id: egui::Id,
    can_left: bool,
    can_right: bool,
) -> isize {
    if (!can_left && !can_right) || !ui.rect_contains_pointer(strip_rect) {
        return 0;
    }
    let dx = ui.input(|i| {
        if i.smooth_scroll_delta.x.is_finite() && i.smooth_scroll_delta.x.abs() >= 0.1_f32 {
            i.smooth_scroll_delta.x
        } else if i.modifiers.shift
            && i.smooth_scroll_delta.y.is_finite()
            && i.smooth_scroll_delta.y.abs() >= 0.1_f32
        {
            i.smooth_scroll_delta.y
        } else {
            0.0_f32
        }
    });
    if !dx.is_finite() || dx.abs() < 0.1_f32 {
        return 0;
    }
    let prev_acc = ui
        .ctx()
        .data(|d| d.get_temp::<f32>(acc_id).unwrap_or(0.0_f32));
    let (step, acc) = compute_hwheel_step(prev_acc, dx, can_left, can_right);
    ui.ctx().data_mut(|d| d.insert_temp(acc_id, acc));
    step
}

fn expanded_mind_card_height(avail_scroll_h: f32, row_count: usize) -> f32 {
    let gap_y = 8.0_f32;
    let floor_h = 320.0_f32;
    match row_count {
        0 | 1 => (avail_scroll_h - 6.0_f32).floor().max(floor_h),
        2 => ((avail_scroll_h - gap_y - 6.0_f32) * 0.5_f32)
            .floor()
            .max(floor_h),
        _ => ((avail_scroll_h - gap_y - 6.0_f32) * 0.48_f32)
            .floor()
            .clamp(floor_h, 460.0_f32),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LatestChangeSourceTag {
    Shared,
    Asset,
    SharedAndAsset,
}

impl LatestChangeSourceTag {
    fn from_source(source: &RevisionSource) -> Self {
        match source {
            RevisionSource::Workspace { .. } => Self::Shared,
            RevisionSource::Asset { .. } => Self::Asset,
        }
    }

    fn tooltip_label(self) -> &'static str {
        match self {
            Self::Shared => "Shared workspace",
            Self::Asset => "Registered asset",
            Self::SharedAndAsset => "Shared workspace + Registered asset",
        }
    }
}

fn is_noop_metadata_change(rev: &FileRevision) -> bool {
    rev.change_kind == ChangeKind::MetadataOnly
        || (rev.previous.is_some() && rev.byte_delta() == Some(0))
}

fn paint_shared_pause_pill(
    ui: &mut Ui,
    reason: &str,
    ts: Option<i64>,
    root: &Path,
    p: theme::Palette,
    dark: bool,
) {
    let cleaned = sanitize_plain_single_line_preview(&strip_workspace_prefixes(reason, root));
    let pill_txt = match ts {
        Some(t) => format!("Paused · {} · {}", clip(&cleaned, 44), clock(t)),
        None => format!("Paused · {}", clip(&cleaned, 48)),
    };
    let pf = widgets::dual_wash(p, dark, p.amber);
    let pi = p.ink_on(p.amber, pf);
    let pg = WidgetText::from(design::mono_bold(&pill_txt, 9.0_f32).color(pi)).into_galley(
        ui,
        Some(TextWrapMode::Truncate),
        (ui.available_width() - 8.0_f32).max(60.0_f32),
        TextStyle::Small,
    );
    let psz = pg.size();
    let (pr, presp) =
        ui.allocate_exact_size(vec2((psz.x + 10.0_f32).ceil(), 15.0_f32), Sense::hover());
    ui.painter().rect(
        pr,
        CornerRadius::same(6),
        pf,
        Stroke::new(0.7_f32, widgets::dual_border(p, dark, p.amber)),
        StrokeKind::Inside,
    );
    ui.painter().galley(
        pos2(
            pr.center().x - psz.x * 0.5_f32,
            pr.center().y - psz.y * 0.5_f32,
        ),
        pg,
        pi,
    );
    presp.on_hover_text(format!("All minds paused · {reason}"));
}

fn compute_shared_pause<'a>(visible: &[&'a PersonaNow]) -> Option<(&'a str, Option<i64>)> {
    if visible.len() < 2 {
        return None;
    }
    let mut shared_reason: Option<&'a str> = None;
    let mut latest_ts: Option<i64> = None;
    for &pr in visible {
        if pr.state != NowState::Paused {
            return None;
        }
        let reason = pr
            .pause_reason
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())?;
        match shared_reason {
            None => shared_reason = Some(reason),
            Some(prev) if prev.eq_ignore_ascii_case(reason) => {}
            Some(_) => return None,
        }
        if let Some(ts) = pr.paused_at.filter(|&t| t > 0) {
            latest_ts = Some(latest_ts.map_or(ts, |prev| prev.max(ts)));
        }
    }
    shared_reason.map(|r| (r, latest_ts))
}

struct LatestChangeCard<'a> {
    rev: &'a FileRevision,
    paired_rev_id: Option<u64>,
    source_tag: LatestChangeSourceTag,
}

impl LatestChangeCard<'_> {
    fn is_selected(&self, active_rev_id: Option<u64>) -> bool {
        active_rev_id.is_some_and(|id| id == self.rev.id || self.paired_rev_id == Some(id))
    }
}

fn revision_stem_key(rev: &FileRevision) -> String {
    let short = rev.short_name();
    let stem = Path::new(short)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(short);
    stem.to_ascii_lowercase()
}

fn collapse_latest_change_pairs<'a>(
    raw_revs: &[&'a FileRevision],
    limit: usize,
) -> (Vec<LatestChangeCard<'a>>, usize) {
    let mut cards: Vec<LatestChangeCard<'a>> = Vec::with_capacity(raw_revs.len().min(limit));
    let mut open_single_idx: BTreeMap<(String, String, String), usize> = BTreeMap::new();
    let mut merged_pairs: usize = 0;

    for &rev in raw_revs {
        let incoming_tag = LatestChangeSourceTag::from_source(&rev.source);
        let digest = rev.current.blob_digest.trim();
        let key = if !digest.is_empty() {
            Some((
                rev.persona_id.trim().to_owned(),
                digest.to_ascii_lowercase(),
                revision_stem_key(rev),
            ))
        } else {
            None
        };

        if let Some(ref k) = key {
            if let Some(&idx) = open_single_idx.get(k) {
                let existing_tag = cards[idx].source_tag;
                if existing_tag != incoming_tag
                    && existing_tag != LatestChangeSourceTag::SharedAndAsset
                {
                    let existing_rev = cards[idx].rev;
                    let existing_has_ext = !existing_rev.ext().is_empty();
                    let incoming_has_ext = !rev.ext().is_empty();
                    let choose_incoming = match (&existing_rev.source, &rev.source) {
                        (RevisionSource::Workspace { .. }, RevisionSource::Asset { .. }) => {
                            (incoming_has_ext || !existing_has_ext)
                                && (rev.previous.is_some() || existing_rev.previous.is_none())
                        }
                        (RevisionSource::Asset { .. }, RevisionSource::Workspace { .. }) => {
                            (incoming_has_ext && !existing_has_ext)
                                || (rev.previous.is_some() && existing_rev.previous.is_none())
                        }
                        _ => false,
                    };
                    if choose_incoming {
                        cards[idx].paired_rev_id = Some(existing_rev.id);
                        cards[idx].rev = rev;
                    } else {
                        cards[idx].paired_rev_id = Some(rev.id);
                    }
                    cards[idx].source_tag = LatestChangeSourceTag::SharedAndAsset;
                    open_single_idx.remove(k);
                    merged_pairs = merged_pairs.saturating_add(1);
                    continue;
                }
            }
        }

        if cards.len() >= limit {
            continue;
        }
        let idx = cards.len();
        cards.push(LatestChangeCard {
            rev,
            paired_rev_id: None,
            source_tag: incoming_tag,
        });
        if let Some(k) = key {
            open_single_idx.entry(k).or_insert(idx);
        }
    }

    // Prioritize real content diffs ahead of `0 B` metadata no-ops while preserving recency within each tier.
    let (mut real_diffs, noop_diffs): (Vec<_>, Vec<_>) = cards
        .into_iter()
        .partition(|c| !is_noop_metadata_change(c.rev));
    real_diffs.extend(noop_diffs);

    (real_diffs, merged_pairs)
}

fn measure_delta_micro_pill_w(ui: &Ui, text: &str) -> f32 {
    let galley = WidgetText::from(RichText::new(text).monospace().size(9.0_f32)).into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    (galley.size().x + 8.0_f32).ceil()
}

fn paint_delta_micro_pill(ui: &mut Ui, text: &str, tone: Color32, p: theme::Palette) {
    let fill = p.wash(tone);
    let ink = p.ink_on(tone, fill);
    let border = p.border_for(tone);
    let galley = WidgetText::from(RichText::new(text).monospace().size(9.0_f32).color(ink))
        .into_galley(
            ui,
            Some(TextWrapMode::Extend),
            f32::INFINITY,
            TextStyle::Small,
        );
    let pad_x = 4.0_f32;
    let pad_y = 1.5_f32;
    let desired = vec2(
        (galley.size().x + pad_x * 2.0_f32).ceil(),
        (galley.size().y + pad_y * 2.0_f32).ceil().max(14.5_f32),
    );
    let (rect, _) = ui.allocate_exact_size(desired, Sense::hover());
    let painter = ui.painter();
    painter.rect(
        rect,
        CornerRadius::same(4),
        fill,
        Stroke::new(0.75_f32, border),
        StrokeKind::Inside,
    );
    let gsz = galley.size();
    painter.galley(
        pos2(rect.left() + pad_x, rect.center().y - gsz.y * 0.5_f32),
        galley,
        ink,
    );
}

fn paint_bounded_change_label(
    ui: &mut Ui,
    rich: RichText,
    max_w: f32,
    row_h: f32,
    fallback_col: Color32,
) {
    let cap_w = max_w.max(24.0_f32);
    let galley = WidgetText::from(rich).into_galley(
        ui,
        Some(TextWrapMode::Truncate),
        cap_w,
        TextStyle::Body,
    );
    let gsz = galley.size();
    let alloc_w = gsz.x.min(cap_w).ceil().max(1.0_f32);
    let (rect, _) = ui.allocate_exact_size(vec2(alloc_w, row_h), Sense::hover());
    ui.painter().galley(
        pos2(rect.left(), rect.center().y - gsz.y * 0.5_f32),
        galley,
        fallback_col,
    );
}

fn format_change_timestamp(unix_secs: i64, now_secs: i64) -> String {
    if unix_secs <= 0 {
        return "-".to_owned();
    }
    if now_secs >= unix_secs {
        let elapsed = now_secs - unix_secs;
        if elapsed < 45 {
            return "just now".to_owned();
        }
        if elapsed < 3600 {
            return format!("{}m ago", elapsed / 60);
        }
        if elapsed < 86_400 {
            return format!("{}h ago", elapsed / 3600);
        }
    }
    format!("{} UTC", clock(unix_secs))
}

fn format_change_byte_delta(delta: i64) -> String {
    let sign = if delta > 0 {
        "+"
    } else if delta < 0 {
        "-"
    } else {
        ""
    };
    let mag = delta.unsigned_abs();
    if mag >= 1_048_576 {
        format!("{sign}{:.1} MB", mag as f64 / 1_048_576.0_f64)
    } else if mag >= 1024 {
        format!("{sign}{:.1} KB", mag as f64 / 1024.0_f64)
    } else {
        format!("{sign}{mag} B")
    }
}

fn delta_card_key_chip(
    rev: &FileRevision,
    delta: Option<&DeltaResult>,
    thumb_rect: Rect,
    p: theme::Palette,
) -> Option<(String, Color32)> {
    let thumb_has_code_stat = thumb_rect.width() >= 72.0_f32 && thumb_rect.height() >= 28.0_f32;
    let thumb_has_metric_stat = thumb_rect.width() >= 76.0_f32 && thumb_rect.height() >= 48.0_f32;
    let thumb_has_image_stat = thumb_rect.width() >= 34.0_f32 && thumb_rect.height() >= 20.0_f32;
    if let Some(d) = delta {
        match &d.visual {
            DeltaVisual::Code(c) if c.added_lines > 0 || c.removed_lines > 0 => {
                if !thumb_has_code_stat || rev.byte_delta().is_none() {
                    let tone = if c.added_lines >= c.removed_lines {
                        theme::GREEN
                    } else {
                        CORAL
                    };
                    return Some((format!("+{} -{}", c.added_lines, c.removed_lines), tone));
                }
            }
            DeltaVisual::Metrics(_) if thumb_has_metric_stat => {
                if let Some(bd) = rev.byte_delta() {
                    let tone = if bd > 0 {
                        theme::GREEN
                    } else if bd < 0 {
                        CORAL
                    } else {
                        p.muted
                    };
                    return Some((format_change_byte_delta(bd), tone));
                }
            }
            DeltaVisual::Image(img) if img.changed_pct.is_some() && thumb_has_image_stat => {
                if let Some((txt, col)) = d.chips.iter().find(|(t, _)| !t.starts_with('Δ')) {
                    return Some((txt.replace('\u{2212}', "-"), *col));
                }
            }
            _ => {
                if let Some((txt, col)) = d.chips.first() {
                    return Some((txt.replace('\u{2212}', "-"), *col));
                }
            }
        }
    }
    if let Some(bd) = rev.byte_delta() {
        let tone = if bd > 0 {
            theme::GREEN
        } else if bd < 0 {
            CORAL
        } else {
            p.muted
        };
        return Some((format_change_byte_delta(bd), tone));
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn paint_latest_change_card(
    ui: &mut Ui,
    view: &View,
    card: &LatestChangeCard<'_>,
    delta_service: &mut DeltaService,
    selected: bool,
    card_w: f32,
    card_h: f32,
    now_unix: i64,
    focus: &mut Focus,
    output: &mut DockOutput,
    p: theme::Palette,
    dark: bool,
) {
    let rev = card.rev;
    let w = card_w.max(160.0_f32);
    let h = card_h.max(112.0_f32);
    let (alloc_id, slot_rect) = ui.allocate_space(vec2(w, h));
    let delta = if ui.is_rect_visible(slot_rect.expand(w * 0.5_f32)) {
        delta_service.get_or_request(rev.delta_key(), Priority::Visible)
    } else {
        delta_service.get(&rev.delta_key())
    };
    if !ui.is_rect_visible(slot_rect) {
        let _ = ui.interact(slot_rect, alloc_id, Sense::hover());
        return;
    }

    let persona_name = if rev.persona_id.is_empty() {
        ""
    } else {
        view.model.label(&rev.persona_id)
    };
    let persona_color = if rev.persona_id.is_empty() {
        p.accent
    } else {
        view.color(&rev.persona_id)
    };

    let corner = CornerRadius::same(9);
    let margin = Margin::symmetric(9, 7);
    let inner_w = (w - f32::from(margin.left + margin.right)).max(120.0_f32);
    let inner_h = (h - f32::from(margin.top + margin.bottom)).max(92.0_f32);
    let gap_y = 4.0_f32;
    let row1_h = 20.0_f32;
    let row3_h = 18.0_f32;
    let row4_h = 16.0_f32;
    let fixed_h = row1_h + row3_h + row4_h + gap_y * 3.0_f32;
    let thumb_h = (inner_h - fixed_h).clamp(32.0_f32, 96.0_f32);

    let hovered = ui.is_enabled() && ui.rect_contains_pointer(slot_rect);
    let fill = if selected {
        p.panel
            .lerp_to_gamma(persona_color, if dark { 0.12_f32 } else { 0.065_f32 })
    } else if hovered {
        p.panel
            .lerp_to_gamma(p.hover, if dark { 0.45_f32 } else { 0.55_f32 })
    } else {
        p.panel
    };
    let border_col = if selected {
        p.ink_on(persona_color, fill)
    } else if hovered {
        p.border_for(persona_color)
    } else {
        p.border
    };
    let stroke_w = if selected { 1.35_f32 } else { 0.9_f32 };

    let (fmt_tag, fmt_tone) = widgets::format_pill(&rev.current.path);
    let rev_badge = rev.rev_badge();
    let ts_label = format_change_timestamp(rev.created, now_unix);
    let headline = revision_headline_text(rev, delta.as_deref());

    let outer = ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(slot_rect)
            .layout(egui::Layout::top_down(Align::Min)),
        |ui| {
            ui.set_width(w);
            ui.set_min_height(h);
            ui.set_max_height(h);

            egui::Frame::new()
                .fill(fill)
                .stroke(Stroke::new(stroke_w, border_col))
                .corner_radius(corner)
                .shadow(p.shadow())
                .inner_margin(margin)
                .show(ui, |ui| {
                    ui.set_width(inner_w);
                    ui.set_min_height(inner_h);
                    ui.set_max_height(inner_h);
                    ui.spacing_mut().item_spacing.y = gap_y;

                    // Row 1 (20px): Persona dot + name + format pill + rev_badge | timestamp
                    // (storage origin `Asset`/`Shared` lives cleanly in hover tooltip!).
                    egui::Sides::new()
                        .height(row1_h)
                        .spacing(6.0_f32)
                        .shrink_left()
                        .show(
                            ui,
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 3.5_f32;
                                let (dot_r, _) =
                                    ui.allocate_exact_size(vec2(8.0_f32, 8.0_f32), Sense::hover());
                                let dot_ink = p.ink_on(persona_color, fill);
                                ui.painter().circle_filled(
                                    dot_r.center(),
                                    4.0_f32,
                                    dot_ink.gamma_multiply(0.24_f32),
                                );
                                ui.painter().circle_filled(dot_r.center(), 2.3_f32, dot_ink);

                                let name_disp = if persona_name.trim().is_empty() {
                                    rev.persona_id.as_str()
                                } else {
                                    persona_name
                                };
                                let fmt_w = measure_delta_micro_pill_w(ui, fmt_tag);
                                let rev_w = measure_delta_micro_pill_w(ui, &rev_badge);
                                let rem_after_dot = ui.available_width();
                                let show_rev_pill =
                                    rem_after_dot - (fmt_w + rev_w + 7.0_f32) >= 48.0_f32;
                                let pills_reserve = fmt_w
                                    + if show_rev_pill { rev_w + 3.5_f32 } else { 0.0_f32 }
                                    + 3.5_f32;
                                let name_cap = (rem_after_dot - pills_reserve).max(
                                    44.0_f32.min((rem_after_dot - fmt_w - 3.5_f32).max(28.0_f32)),
                                );
                                paint_bounded_change_label(
                                    ui,
                                    design::medium(name_disp, 11.0_f32).color(p.text),
                                    name_cap,
                                    row1_h,
                                    p.text,
                                );

                                paint_delta_micro_pill(ui, fmt_tag, fmt_tone, p);
                                if show_rev_pill {
                                    paint_delta_micro_pill(ui, &rev_badge, p.muted, p);
                                }
                            },
                            |ui| {
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&ts_label)
                                            .monospace()
                                            .size(9.5_f32)
                                            .color(p.muted),
                                    )
                                    .extend()
                                    .selectable(false),
                                );
                            },
                        );

                    // Row 2 (flex visual preview): crisp miniature delta thumbnail
                    let (thumb_rect, _) =
                        ui.allocate_exact_size(vec2(inner_w, thumb_h), Sense::hover());
                    delta::ui::paint_delta_mini_thumb(
                        ui,
                        thumb_rect,
                        rev,
                        delta.as_deref(),
                        delta_service,
                        persona_color,
                        p,
                        dark,
                    );

                    let key_chip = delta_card_key_chip(rev, delta.as_deref(), thumb_rect, p);

                    // Row 3 (18px): Filename bold truncated | key change chip
                    egui::Sides::new()
                        .height(row3_h)
                        .spacing(6.0_f32)
                        .shrink_left()
                        .show(
                            ui,
                            |ui| {
                                let name_w = ui.available_width().max(40.0_f32);
                                let fitted_name = theme::elide_filename_to_width(
                                    ui,
                                    rev.short_name(),
                                    name_w,
                                    |s| design::semibold(s, 12.2_f32).color(p.text),
                                );
                                ui.add(
                                    egui::Label::new(
                                        design::semibold(fitted_name.as_ref(), 12.2_f32)
                                            .color(p.text),
                                    )
                                    .truncate()
                                    .selectable(false),
                                );
                            },
                            |ui| {
                                if let Some((ref chip_txt, chip_col)) = key_chip {
                                    paint_delta_micro_pill(ui, chip_txt, chip_col, p);
                                }
                            },
                        );

                    // Row 4 (16px): Avoid duplicating line-1 diff text already visible inside the preview box!
                    let preview_shows_lines = delta.as_deref().is_some_and(|d| {
                        matches!(d.visual, DeltaVisual::Code(_) | DeltaVisual::Document(_))
                    });
                    let subtitle = if preview_shows_lines
                        || headline.starts_with('+')
                        || headline.starts_with('-')
                    {
                        let size_part = rev
                            .current
                            .bytes
                            .map(format_bytes)
                            .unwrap_or_default();
                        let line_part = delta.as_deref().and_then(|d| match &d.visual {
                            DeltaVisual::Code(c) if c.added_lines + c.removed_lines > 0 => {
                                Some(format!("+{} −{} lines", c.added_lines, c.removed_lines))
                            }
                            DeltaVisual::Document(doc)
                                if doc.added_lines + doc.removed_lines > 0 =>
                            {
                                Some(format!("+{} −{} lines", doc.added_lines, doc.removed_lines))
                            }
                            _ => None,
                        });
                        match (size_part.is_empty(), line_part) {
                            (false, Some(lp)) => format!("{size_part} · {lp}"),
                            (false, None) => size_part,
                            (true, Some(lp)) => lp,
                            (true, None) => match rev.change_kind {
                                ChangeKind::Created => "Created file".to_owned(),
                                ChangeKind::PathRecreated => "Recreated file".to_owned(),
                                ChangeKind::Retired => "Retired file".to_owned(),
                                ChangeKind::MetadataOnly => "Updated metadata".to_owned(),
                                ChangeKind::Modified => "Updated file".to_owned(),
                            },
                        }
                    } else {
                        headline.clone()
                    };
                    ui.allocate_ui_with_layout(
                        vec2(inner_w, row4_h),
                        egui::Layout::left_to_right(Align::Center),
                        |ui| {
                            ui.set_width(inner_w);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&subtitle).size(10.5_f32).color(p.muted),
                                )
                                .truncate()
                                .selectable(false),
                            );
                        },
                    );
                })
        },
    );

    let card_rect = outer.inner.response.rect;
    design::specimen_card_chrome(
        ui.painter(),
        card_rect,
        9.0_f32,
        selected.then_some(persona_color),
        p,
        dark,
    );

    let card_id = ui.id().with(("delta-card", rev.id, &rev.current.blob_digest));
    let mut resp = ui
        .interact(card_rect, card_id, Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);

    let source_tip = card.source_tag.tooltip_label();
    resp = resp.on_hover_ui(|ui| {
        let mut tip = format!("{} ({} · {})", rev.current.path, rev_badge, source_tip);
        let who = if persona_name.trim().is_empty() {
            rev.persona_id.as_str()
        } else {
            persona_name
        };
        if !who.is_empty() {
            tip.push_str(&format!("\nBy {who} · {ts_label}"));
        }
        if !headline.is_empty() {
            tip.push_str(&format!("\n{headline}"));
        }
        let desc_trimmed = rev.description.trim();
        if !desc_trimmed.is_empty() && desc_trimmed != headline {
            tip.push_str(&format!("\n\n{desc_trimmed}"));
        }
        if let Some(bd) = rev.byte_delta() {
            tip.push_str(&format!("\nSize delta: {}", format_change_byte_delta(bd)));
        }
        ui.label(tip);
    });

    if resp.clicked() {
        if !rev.persona_id.is_empty() {
            *focus = Focus::Persona(rev.persona_id.clone());
        }
        output.select_revision = Some(rev.id);
        output.open_delta_on_stage = Some(rev.id);
    }
}

fn refresh_latest_changes_cache(
    cache: &mut Option<LatestChangesCache>,
    scope_work: Option<&str>,
    ledger: &FileRevisionLedger,
) -> bool {
    if let Some(existing) = cache.as_ref() {
        if existing.ledger_gen == ledger.generation
            && existing.revisions_len == ledger.revisions.len()
            && existing.scope_work.as_deref() == scope_work
        {
            return existing.all_changes_noop;
        }
    }
    let raw_latest_revs: Vec<&FileRevision> = match scope_work {
        Some(wid) => ledger.latest_for_work(wid, usize::MAX),
        None => ledger.latest_revisions(usize::MAX),
    };
    let (cards, merged_pairs) = collapse_latest_change_pairs(&raw_latest_revs, usize::MAX);
    let all_changes_noop =
        !cards.is_empty() && cards.iter().all(|c| is_noop_metadata_change(c.rev));
    let entries = cards
        .iter()
        .map(|card| CachedLatestChangeEntry {
            rev_id: card.rev.id,
            paired_rev_id: card.paired_rev_id,
            source_tag: card.source_tag,
        })
        .collect();
    *cache = Some(LatestChangesCache {
        ledger_gen: ledger.generation,
        revisions_len: ledger.revisions.len(),
        scope_work: scope_work.map(str::to_owned),
        entries,
        merged_pairs,
        all_changes_noop,
    });
    all_changes_noop
}

#[allow(clippy::too_many_arguments)]
fn show_mode_live_and_changes(
    ui: &mut Ui,
    in_central_panel: bool,
    view: &View,
    state: &mut StreamMonitorState,
    ordered: &[&PersonaNow],
    scoped_rev_count: usize,
    ledger: &FileRevisionLedger,
    delta_service: &mut DeltaService,
    selected_rev_id: Option<u64>,
    time: f64,
    now_unix: i64,
    focus: &mut Focus,
    actions: &mut Actions,
    output: &mut DockOutput,
    p: theme::Palette,
    dark: bool,
    bg: Color32,
) {
    let any_live = ordered.iter().any(|pr| pr.state.is_live());
    let visible: Vec<&PersonaNow> = if state.filter_live_only && any_live {
        ordered.iter().copied().filter(|pr| pr.state.is_live()).collect()
    } else {
        ordered.to_vec()
    };
    let _ = scoped_rev_count;
    let shared_pause = compute_shared_pause(&visible);
    let shared_pause_reason = shared_pause.map(|(r, _)| r);
    let all_changes_noop =
        refresh_latest_changes_cache(&mut state.latest_changes_cache, view.scope_work, ledger);
    let (latest_entries, _merged_pairs): (&[CachedLatestChangeEntry], usize) = state
        .latest_changes_cache
        .as_ref()
        .map_or((&[], 0), |c| (c.entries.as_slice(), c.merged_pairs));
    // Exact count invariant: `visible + hidden_left + hidden_right == latest_changes_count`.
    let latest_changes_count = latest_entries.len();
    let active_selected_rev = selected_rev_id.or(state.selected_delta_rev);

    if visible.is_empty() && latest_entries.is_empty() {
        ui.label(
            RichText::new("No personas or visual file changes in this workspace scope yet.")
                .size(12.0_f32)
                .color(p.muted),
        );
        return;
    }

    let avail_w = ui.available_width().max(260.0_f32);
    let avail_h = if in_central_panel {
        ui.available_height().max(144.0_f32)
    } else {
        ui.available_height().max(1.0_f32)
    };
    let live_n = visible.iter().filter(|pr| pr.state.is_live()).count();
    let use_split = avail_w >= 960.0_f32 && !latest_entries.is_empty() && !visible.is_empty();
    let mut card_interactions: Vec<(String, MindCardInteraction)> = Vec::new();

    if use_split {
        let sep_w = 11.0_f32;
        let collapsed_rail_w = 34.0_f32;
        let usable_split_w = (avail_w - sep_w).max(520.0_f32);
        // Priority for readable living minds (`min_card_w = 220px`): auto-tuck `CHANGES` to its
        // sleek rail when all diffs are `0 B` metadata no-ops OR when split width is too tight.
        let four_minds_min_w = 4.0_f32 * 220.0_f32 + 3.0_f32 * 8.0_f32 + 4.0_f32; // 908px
        let default_collapse = all_changes_noop
            || (visible.len() == 4 && usable_split_w < four_minds_min_w + 188.0_f32);
        let changes_collapsed =
            latest_changes_collapsed_override(ui.ctx()).unwrap_or(default_collapse);
        let mut toggle_changes_collapsed = false;
        let (left_w, right_w) = if changes_collapsed {
            let lw = (avail_w - sep_w - collapsed_rail_w).max(320.0_f32);
            (lw, (avail_w - lw - sep_w).max(28.0_f32))
        } else {
            let card_count = visible.len().max(live_n);
            let left_frac = if card_count >= 4 {
                0.79_f32
            } else if card_count == 3 {
                if live_n >= 3 {
                    0.70_f32
                } else {
                    0.68_f32
                }
            } else if card_count == 2 {
                0.62_f32
            } else {
                0.54_f32
            };
            let right_min = if card_count >= 4 {
                188.0_f32
            } else if card_count == 3 {
                232.0_f32
            } else {
                256.0_f32
            };
            let target_cols = card_count.clamp(1, 4);
            let per_card_target = if target_cols >= 4 { 224.0_f32 } else { 228.0_f32 };
            let cards_min_left = (target_cols as f32) * per_card_target
                + (target_cols.saturating_sub(1) as f32) * 8.0_f32
                + 4.0_f32;
            let max_left = (usable_split_w - right_min).max(320.0_f32);
            let base_left = usable_split_w * left_frac;
            let desired_left = base_left.max(cards_min_left);
            let lw = desired_left.floor().clamp(320.0_f32, max_left);
            let rw = (usable_split_w - lw).max(180.0_f32);
            (lw, rw)
        };
        let sub_hdr_h = 16.0_f32;
        let mut jump_to_sequence = false;

        ui.allocate_ui_with_layout(
            vec2(avail_w, avail_h),
            egui::Layout::left_to_right(Align::Min),
            |ui| {
                ui.spacing_mut().item_spacing.x = 0.0_f32;

                // Left pane: Adaptive live-weighted Mind Streams (fits all 4 minds simultaneously!)
                ui.allocate_ui_with_layout(
                    vec2(left_w, avail_h),
                    egui::Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(left_w);
                        ui.set_min_height(avail_h);
                        ui.set_max_height(avail_h);
                        ui.spacing_mut().item_spacing.y = 2.0_f32;

                        let est_pane_scroll_h = (avail_h - sub_hdr_h - 2.0_f32).max(0.0_f32);
                        let expanded_vgrid = in_central_panel && est_pane_scroll_h >= 320.0_f32;
                        let expanded_cols: usize = if visible.len() >= 4 && left_w >= 916.0_f32 {
                            4
                        } else if visible.len() >= 3 && left_w >= 686.0_f32 {
                            3
                        } else if visible.len() >= 2 && left_w >= 456.0_f32 {
                            2
                        } else {
                            1
                        };
                        let expanded_rows = visible.len().div_ceil(expanded_cols.max(1)).max(1);
                        let expanded_card_h =
                            expanded_mind_card_height(est_pane_scroll_h, expanded_rows);
                        let expanded_vnudge_id =
                            egui::Id::new("stage-live-minds-expanded-vnudge");
                        let expanded_voff_id = egui::Id::new("stage-live-minds-expanded-voff");
                        let prev_voff = ui
                            .ctx()
                            .data(|d| d.get_temp::<f32>(expanded_voff_id).unwrap_or(0.0_f32));
                        let row_stride_y = expanded_card_h + 8.0_f32;
                        let hidden_live_below = if expanded_vgrid && live_n > 0 {
                            let vis_bottom = prev_voff + est_pane_scroll_h;
                            visible
                                .iter()
                                .enumerate()
                                .filter(|&(idx, pr)| {
                                    let row = idx / expanded_cols.max(1);
                                    pr.state.is_live()
                                        && (row as f32) * row_stride_y + expanded_card_h * 0.78_f32
                                            > vis_bottom
                                })
                                .count()
                        } else {
                            0
                        };

                        let minds_gap = 8.0_f32;
                        let minds_edge_pad = 2.0_f32;
                        let minds_win_id = egui::Id::new((
                            "stage-live-minds-split-start",
                            view.scope_work,
                            state.filter_live_only,
                        ));
                        let minds_saved_start = ui
                            .ctx()
                            .data(|d| d.get_temp::<usize>(minds_win_id).unwrap_or(0));
                        let minds_max_w = match visible.len() {
                            0 | 1 => 520.0_f32,
                            2 => 440.0_f32,
                            _ => 404.0_f32,
                        };
                        let minds_win = solve_whole_card_window(WholeCardWindowSpec {
                            total: visible.len(),
                            avail_w: left_w,
                            desired_start: minds_saved_start,
                            anchor_to_end: false,
                            min_card_w: 220.0_f32,
                            max_card_w: minds_max_w,
                            gap: minds_gap,
                            edge_pad_x: minds_edge_pad,
                            left_rail_w: 0.0_f32,
                            right_rail_w: 0.0_f32,
                        });
                        let mut next_minds_start: Option<usize> =
                            (minds_win.start_idx != minds_saved_start)
                                .then_some(minds_win.start_idx);
                        let minds_vis_end = minds_win
                            .start_idx
                            .saturating_add(minds_win.visible_count)
                            .min(visible.len());
                        let hidden_live_right = visible[minds_vis_end..]
                            .iter()
                            .filter(|pr| pr.state.is_live())
                            .count();
                        let minds_nav_tone = if any_live { TEAL } else { p.accent };

                        egui::Sides::new()
                            .height(sub_hdr_h)
                            .spacing(6.0_f32)
                            .shrink_left()
                            .show(
                                ui,
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                    let minds_lbl = if live_n > 0 {
                                        format!("LIVE MINDS · {}", visible.len())
                                    } else {
                                        format!("MINDS · {}", visible.len())
                                    };
                                    ui.label(
                                        design::mono_bold(minds_lbl, 9.5_f32)
                                            .extra_letter_spacing(0.8_f32)
                                            .color(if any_live {
                                                p.ink_on(TEAL, bg)
                                            } else {
                                                p.muted
                                            }),
                                    );
                                    // Deduplicated dock-level shared pause pill (replaces 4× coral card banners!)
                                    if let Some((reason, ts)) = shared_pause {
                                        paint_shared_pause_pill(ui, reason, ts, view.root, p, dark);
                                    }
                                },
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0_f32;
                                    if expanded_vgrid {
                                        if hidden_live_below > 0
                                            && paint_live_overflow_header_pill(
                                                ui,
                                                hidden_live_below,
                                                p,
                                                dark,
                                            )
                                        {
                                            ui.ctx().data_mut(|d| {
                                                d.insert_temp(
                                                    expanded_vnudge_id,
                                                    prev_voff + row_stride_y,
                                                );
                                            });
                                            ui.ctx().request_repaint();
                                        }
                                    } else {
                                        if minds_win.hidden_right > 0 {
                                            let r_lbl = if hidden_live_right > 0 {
                                                format!("+{hidden_live_right} live ›")
                                            } else if minds_win.hidden_right == 1 {
                                                if let Some(hidden_p) = visible.get(minds_vis_end) {
                                                    format!("+1: {} ›", clip(&hidden_p.label, 12))
                                                } else {
                                                    "+1 more ›".to_owned()
                                                }
                                            } else if left_w < 380.0_f32 {
                                                format!("+{} ›", minds_win.hidden_right)
                                            } else {
                                                format!("+{} more ›", minds_win.hidden_right)
                                            };
                                            let r_tip = if hidden_live_right > 0 {
                                                format!(
                                                    "Show next personas ({hidden_live_right} more live)"
                                                )
                                            } else {
                                                format!(
                                                    "Show next {} personas",
                                                    minds_win.hidden_right
                                                )
                                            };
                                            if paint_header_overflow_nav_pill(
                                                ui,
                                                &r_lbl,
                                                minds_nav_tone,
                                                &r_tip,
                                                p,
                                                dark,
                                            ) {
                                                next_minds_start = Some(
                                                    minds_win.start_idx.saturating_add(
                                                        minds_win.visible_count.max(1),
                                                    ),
                                                );
                                            }
                                        }
                                        if minds_win.hidden_left > 0 {
                                            let l_lbl = if left_w < 340.0_f32 {
                                                "‹".to_owned()
                                            } else {
                                                format!("‹ +{}", minds_win.hidden_left)
                                            };
                                            if paint_header_overflow_nav_pill(
                                                ui,
                                                &l_lbl,
                                                minds_nav_tone,
                                                "Show previous personas",
                                                p,
                                                dark,
                                            ) {
                                                next_minds_start = Some(
                                                    minds_win.start_idx.saturating_sub(
                                                        minds_win.visible_count.max(1),
                                                    ),
                                                );
                                            }
                                        }
                                    }
                                },
                            );

                        let pane_scroll_h = ui.available_height().max(0.0_f32);
                        if expanded_vgrid {
                            let cols = expanded_cols;
                            let gap_x = 8.0_f32;
                            let card_h = expanded_mind_card_height(pane_scroll_h, expanded_rows);
                            let card_w = ((left_w
                                - 10.0_f32
                                - gap_x * cols.saturating_sub(1) as f32)
                                / cols.max(1) as f32)
                                .floor()
                                .max(220.0_f32);
                            let mut vscroll = egui::ScrollArea::vertical()
                                .id_salt("stage-live-minds-expanded-vscroll")
                                .max_height(pane_scroll_h)
                                .auto_shrink([false, false]);
                            if let Some(off) = ui
                                .ctx()
                                .data_mut(|d| d.remove_temp::<f32>(expanded_vnudge_id))
                            {
                                vscroll = vscroll.vertical_scroll_offset(off);
                            }
                            let vscroll_out = vscroll.show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 8.0_f32;
                                for chunk in visible.chunks(cols.max(1)) {
                                    ui.horizontal_top(|ui| {
                                        ui.spacing_mut().item_spacing.x = gap_x;
                                        for &person in chunk {
                                            let pred = Rect::from_min_size(
                                                ui.cursor().min,
                                                vec2(card_w, card_h),
                                            );
                                            let eff_work =
                                                view.scope_work.or(person.work.as_deref());
                                            let p_rev = if ui.is_rect_visible(pred) {
                                                latest_scoped_for_persona(
                                                    ledger,
                                                    &person.id,
                                                    eff_work,
                                                )
                                            } else {
                                                None
                                            };
                                            let rev_cnt = scoped_persona_revision_count(
                                                ledger,
                                                &person.id,
                                                eff_work,
                                            );
                                            let pref =
                                                state.card_strip_pref.get(&person.id).copied();
                                            let inter = paint_mind_card_with_delta(
                                                ui,
                                                view,
                                                person,
                                                state.trace(&person.id),
                                                p_rev,
                                                rev_cnt,
                                                Some(delta_service),
                                                pref,
                                                shared_pause_reason,
                                                card_w,
                                                card_h,
                                                true,
                                                time,
                                                now_unix,
                                                focus,
                                                p,
                                                dark,
                                            );
                                            card_interactions.push((person.id.clone(), inter));
                                        }
                                    });
                                }
                            });
                            ui.ctx().data_mut(|d| {
                                d.insert_temp(expanded_voff_id, vscroll_out.state.offset.y);
                            });
                        } else {
                            let card_h = (pane_scroll_h - 1.0_f32).max(80.0_f32).min(pane_scroll_h);
                            let card_w = minds_win.card_w;
                            let card_expanded = card_h >= 210.0_f32;
                            let strip_rect = Rect::from_min_size(
                                ui.cursor().min,
                                vec2(left_w, pane_scroll_h),
                            );
                            ui.allocate_ui_with_layout(
                                vec2(left_w, pane_scroll_h),
                                egui::Layout::left_to_right(Align::Min),
                                |ui| {
                                    ui.set_width(left_w);
                                    ui.set_min_height(pane_scroll_h);
                                    ui.set_max_height(pane_scroll_h);
                                    ui.spacing_mut().item_spacing.x = 0.0_f32;
                                    ui.add_space(minds_edge_pad);
                                    for (slot_i, &person) in
                                        visible[minds_win.start_idx..minds_vis_end]
                                            .iter()
                                            .enumerate()
                                    {
                                        if slot_i > 0 {
                                            ui.add_space(minds_gap);
                                        }
                                        let eff_work =
                                            view.scope_work.or(person.work.as_deref());
                                        let p_rev = latest_scoped_for_persona(
                                            ledger,
                                            &person.id,
                                            eff_work,
                                        );
                                        let rev_cnt = scoped_persona_revision_count(
                                            ledger,
                                            &person.id,
                                            eff_work,
                                        );
                                        let pref =
                                            state.card_strip_pref.get(&person.id).copied();
                                        let inter = paint_mind_card_with_delta(
                                            ui,
                                            view,
                                            person,
                                            state.trace(&person.id),
                                            p_rev,
                                            rev_cnt,
                                            Some(delta_service),
                                            pref,
                                            shared_pause_reason,
                                            card_w,
                                            card_h,
                                            card_expanded,
                                            time,
                                            now_unix,
                                            focus,
                                            p,
                                            dark,
                                        );
                                        card_interactions.push((person.id.clone(), inter));
                                    }
                                },
                            );
                            let wheel_step = consume_hwheel_card_step(
                                ui,
                                strip_rect,
                                minds_win_id.with("wheel"),
                                minds_win.hidden_left > 0,
                                minds_win.hidden_right > 0,
                            );
                            if wheel_step > 0 {
                                next_minds_start = Some(
                                    minds_win.start_idx.saturating_add(wheel_step as usize),
                                );
                            } else if wheel_step < 0 {
                                next_minds_start = Some(
                                    minds_win
                                        .start_idx
                                        .saturating_sub(wheel_step.unsigned_abs()),
                                );
                            }
                            if let Some(ns) = next_minds_start {
                                ui.ctx().data_mut(|d| d.insert_temp(minds_win_id, ns));
                                if ns != minds_win.start_idx {
                                    ui.ctx().request_repaint();
                                }
                            }
                        }
                    },
                );

                // Vertical 1px hairline divider between Mind Streams and Latest Visual Deltas
                let (sep_r, _) = ui.allocate_exact_size(vec2(sep_w, avail_h), Sense::hover());
                ui.painter().line_segment(
                    [
                        pos2(sep_r.center().x, sep_r.top() + 2.0_f32),
                        pos2(sep_r.center().x, sep_r.bottom() - 2.0_f32),
                    ],
                    Stroke::new(1.0_f32, p.hairline),
                );

                // Right pane: Latest Visual Deltas (collapsible rail to give Live Minds ~95% width)
                if changes_collapsed {
                    ui.allocate_ui_with_layout(
                        vec2(right_w, avail_h),
                        egui::Layout::top_down(Align::Center),
                        |ui| {
                            ui.set_width(right_w);
                            ui.set_min_height(avail_h);
                            ui.set_max_height(avail_h);
                            ui.spacing_mut().item_spacing.y = 6.0_f32;
                            let expand_btn = egui::Button::new(
                                design::semibold("‹", 13.0_f32).color(p.ink_on(p.amber, p.field)),
                            )
                            .fill(p.field)
                            .stroke(Stroke::new(0.8_f32, p.border_for(p.amber)))
                            .corner_radius(CornerRadius::same(6))
                            .min_size(vec2(24.0_f32, 22.0_f32));
                            if ui
                                .add(expand_btn)
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_text(format!(
                                    "Expand Latest Changes ({latest_changes_count})"
                                ))
                                .clicked()
                            {
                                toggle_changes_collapsed = true;
                            }
                            let badge_fill = widgets::dual_wash(p, dark, p.amber);
                            let badge_ink = p.ink_on(p.amber, badge_fill);
                            let (br, bresp) = ui.allocate_exact_size(
                                vec2(28.0_f32, 42.0_f32.min(ui.available_height().max(26.0_f32))),
                                Sense::click(),
                            );
                            ui.painter().rect(
                                br,
                                CornerRadius::same(6),
                                badge_fill,
                                Stroke::new(0.75_f32, p.border_for(p.amber)),
                                StrokeKind::Inside,
                            );
                            let g1 = WidgetText::from(
                                design::mono_bold("Δ", 10.5_f32).color(badge_ink),
                            )
                            .into_galley(
                                ui,
                                Some(TextWrapMode::Extend),
                                f32::INFINITY,
                                TextStyle::Small,
                            );
                            let g2 = WidgetText::from(
                                design::mono_bold(latest_changes_count.to_string(), 9.5_f32)
                                    .color(badge_ink),
                            )
                            .into_galley(
                                ui,
                                Some(TextWrapMode::Extend),
                                f32::INFINITY,
                                TextStyle::Small,
                            );
                            let s1 = g1.size();
                            let s2 = g2.size();
                            ui.painter().galley(
                                pos2(br.center().x - s1.x * 0.5_f32, br.top() + 6.0_f32),
                                g1,
                                badge_ink,
                            );
                            ui.painter().galley(
                                pos2(br.center().x - s2.x * 0.5_f32, br.bottom() - s2.y - 6.0_f32),
                                g2,
                                badge_ink,
                            );
                            if bresp
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_text(format!(
                                    "Show Latest Changes ({latest_changes_count} visual deltas)"
                                ))
                                .clicked()
                            {
                                toggle_changes_collapsed = true;
                            }
                        },
                    );
                } else {
                    ui.allocate_ui_with_layout(
                        vec2(right_w, avail_h),
                        egui::Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_width(right_w);
                            ui.set_min_height(avail_h);
                            ui.set_max_height(avail_h);
                            ui.spacing_mut().item_spacing.y = 2.0_f32;

                            let est_changes_h = (avail_h - sub_hdr_h - 2.0_f32).max(0.0_f32);
                            let changes_vgrid = in_central_panel && est_changes_h >= 360.0_f32;
                            let changes_gap = 8.0_f32;
                            let changes_edge_pad = 2.0_f32;
                            let changes_win_id = egui::Id::new((
                                "stage-latest-changes-split-start",
                                view.scope_work,
                            ));
                            let changes_saved_start = ui
                                .ctx()
                                .data(|d| d.get_temp::<usize>(changes_win_id).unwrap_or(0));
                            let changes_win = solve_whole_card_window(WholeCardWindowSpec {
                                total: latest_entries.len(),
                                avail_w: right_w,
                                desired_start: changes_saved_start,
                                anchor_to_end: false,
                                min_card_w: 184.0_f32,
                                max_card_w: 420.0_f32,
                                gap: changes_gap,
                                edge_pad_x: changes_edge_pad,
                                left_rail_w: 0.0_f32,
                                right_rail_w: 0.0_f32,
                            });
                            let mut next_changes_start: Option<usize> =
                                (changes_win.start_idx != changes_saved_start)
                                    .then_some(changes_win.start_idx);
                            let has_changes_nav = !changes_vgrid
                                && (changes_win.hidden_left > 0 || changes_win.hidden_right > 0);
                            let compact_changes_hdr =
                                right_w < 280.0_f32 || (has_changes_nav && right_w < 410.0_f32);

                            let fold_seq_btn = has_changes_nav && right_w < 340.0_f32;
                            let mut left_jump_seq = false;
                            let mut right_jump_seq = false;
                            egui::Sides::new()
                                .height(sub_hdr_h)
                                .spacing(4.0_f32)
                                .shrink_left()
                                .show(
                                    ui,
                                    |ui| {
                                        let title = if compact_changes_hdr {
                                            format!("CHANGES · {latest_changes_count}")
                                        } else {
                                            format!("LATEST CHANGES · {latest_changes_count}")
                                        };
                                        let title_rt = design::mono_bold(title, 9.5_f32)
                                            .extra_letter_spacing(0.8_f32)
                                            .color(p.ink_on(p.amber, bg));
                                        if fold_seq_btn {
                                            let title_btn = ui
                                                .add(
                                                    egui::Button::new(title_rt)
                                                        .small()
                                                        .frame(false),
                                                )
                                                .on_hover_cursor(CursorIcon::PointingHand)
                                                .on_hover_text(
                                                    "Open full Delta Sequence filmstrip",
                                                );
                                            if title_btn.clicked() {
                                                left_jump_seq = true;
                                            }
                                        } else {
                                            ui.label(title_rt);
                                        }
                                    },
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0_f32;
                                        ui.spacing_mut().button_padding = vec2(4.0_f32, 0.0_f32);
                                        let collapse_btn = ui
                                            .add(
                                                egui::Button::new(
                                                    design::semibold("»", 10.5_f32).color(p.muted),
                                                )
                                                .small()
                                                .fill(p.field)
                                                .stroke(Stroke::new(0.75_f32, p.hairline))
                                                .corner_radius(CornerRadius::same(5))
                                                .min_size(vec2(20.0_f32, sub_hdr_h)),
                                            )
                                            .on_hover_cursor(CursorIcon::PointingHand)
                                            .on_hover_text(
                                                "Collapse Latest Changes to widen Live Minds",
                                            );
                                        if collapse_btn.clicked() {
                                            toggle_changes_collapsed = true;
                                        }
                                        if !fold_seq_btn || has_changes_nav {
                                            let (div_r, _) = ui.allocate_exact_size(
                                                vec2(3.0_f32, 12.0_f32),
                                                Sense::hover(),
                                            );
                                            ui.painter().line_segment(
                                                [
                                                    pos2(div_r.center().x, div_r.top()),
                                                    pos2(div_r.center().x, div_r.bottom()),
                                                ],
                                                Stroke::new(0.8_f32, p.hairline),
                                            );
                                        }
                                        if !fold_seq_btn {
                                            let seq_lbl = if compact_changes_hdr {
                                                "Seq ↗"
                                            } else {
                                                "Sequence ↗"
                                            };
                                            let seq_btn = ui
                                                .add(
                                                    egui::Button::new(
                                                        RichText::new(seq_lbl)
                                                            .monospace()
                                                            .size(9.8_f32)
                                                            .color(p.muted),
                                                    )
                                                    .small()
                                                    .frame(false),
                                                )
                                                .on_hover_cursor(CursorIcon::PointingHand)
                                                .on_hover_text(
                                                    "Open full Delta Sequence filmstrip",
                                                );
                                            if seq_btn.clicked() {
                                                right_jump_seq = true;
                                            }
                                        }
                                        if !changes_vgrid && changes_win.hidden_right > 0 {
                                            let more_lbl = if right_w < 350.0_f32 {
                                                format!("+{} ›", changes_win.hidden_right)
                                            } else {
                                                format!("+{} more ›", changes_win.hidden_right)
                                            };
                                            if paint_header_overflow_nav_pill(
                                                ui,
                                                &more_lbl,
                                                p.amber,
                                                &format!(
                                                    "Show older changes ({} more)",
                                                    changes_win.hidden_right
                                                ),
                                                p,
                                                dark,
                                            ) {
                                                next_changes_start = Some(
                                                    changes_win.start_idx.saturating_add(
                                                        changes_win.visible_count.max(1),
                                                    ),
                                                );
                                            }
                                        }
                                        if !changes_vgrid && changes_win.hidden_left > 0 {
                                            let prev_lbl = if right_w < 320.0_f32 {
                                                "‹".to_owned()
                                            } else {
                                                format!("‹ +{}", changes_win.hidden_left)
                                            };
                                            if paint_header_overflow_nav_pill(
                                                ui,
                                                &prev_lbl,
                                                p.amber,
                                                "Show newer changes",
                                                p,
                                                dark,
                                            ) {
                                                next_changes_start = Some(
                                                    changes_win.start_idx.saturating_sub(
                                                        changes_win.visible_count.max(1),
                                                    ),
                                                );
                                            }
                                        }
                                    },
                                );
                            if left_jump_seq || right_jump_seq {
                                jump_to_sequence = true;
                            }

                            let pane_scroll_h = ui.available_height().max(0.0_f32);
                            if changes_vgrid {
                                let cols: usize = if right_w >= 480.0_f32 { 2 } else { 1 };
                                let gap_x = 8.0_f32;
                                let card_w = ((right_w
                                    - 10.0_f32
                                    - gap_x * cols.saturating_sub(1) as f32)
                                    / cols.max(1) as f32)
                                    .max(180.0_f32);
                                let card_h = 176.0_f32;
                                let total_rows = latest_entries.len().div_ceil(cols.max(1));
                                ui.scope(|ui| {
                                    ui.spacing_mut().item_spacing.y = 8.0_f32;
                                    egui::ScrollArea::vertical()
                                        .id_salt("stage-latest-changes-expanded-vscroll")
                                        .max_height(pane_scroll_h)
                                        .auto_shrink([false, false])
                                        .show_rows(ui, card_h, total_rows, |ui, row_range| {
                                            for row_idx in row_range {
                                                let start = row_idx.saturating_mul(cols.max(1));
                                                let end =
                                                    (start + cols.max(1)).min(latest_entries.len());
                                                if start >= end {
                                                    continue;
                                                }
                                                ui.horizontal_top(|ui| {
                                                    ui.spacing_mut().item_spacing.x = gap_x;
                                                    for &entry in &latest_entries[start..end] {
                                                        if let Some(card) =
                                                            resolve_latest_change_card(ledger, entry)
                                                        {
                                                            paint_latest_change_card(
                                                                ui,
                                                                view,
                                                                &card,
                                                                delta_service,
                                                                card.is_selected(
                                                                    active_selected_rev,
                                                                ),
                                                                card_w,
                                                                card_h,
                                                                now_unix,
                                                                focus,
                                                                output,
                                                                p,
                                                                dark,
                                                            );
                                                        }
                                                    }
                                                });
                                            }
                                        });
                                });
                            } else {
                                let card_h = (pane_scroll_h - 1.0_f32).max(0.0_f32);
                                let card_w = changes_win.card_w;
                                let vis_end = changes_win
                                    .start_idx
                                    .saturating_add(changes_win.visible_count)
                                    .min(latest_entries.len());
                                let strip_rect = Rect::from_min_size(
                                    ui.cursor().min,
                                    vec2(right_w, pane_scroll_h),
                                );
                                ui.allocate_ui_with_layout(
                                    vec2(right_w, pane_scroll_h),
                                    egui::Layout::left_to_right(Align::Min),
                                    |ui| {
                                        ui.set_width(right_w);
                                        ui.set_min_height(pane_scroll_h);
                                        ui.set_max_height(pane_scroll_h);
                                        ui.spacing_mut().item_spacing.x = 0.0_f32;
                                        ui.add_space(changes_edge_pad);
                                        for (slot_i, &entry) in
                                            latest_entries[changes_win.start_idx..vis_end]
                                                .iter()
                                                .enumerate()
                                        {
                                            if slot_i > 0 {
                                                ui.add_space(changes_gap);
                                            }
                                            if let Some(card) =
                                                resolve_latest_change_card(ledger, entry)
                                            {
                                                paint_latest_change_card(
                                                    ui,
                                                    view,
                                                    &card,
                                                    delta_service,
                                                    card.is_selected(active_selected_rev),
                                                    card_w,
                                                    card_h,
                                                    now_unix,
                                                    focus,
                                                    output,
                                                    p,
                                                    dark,
                                                );
                                            }
                                        }
                                    },
                                );
                                let wheel_step = consume_hwheel_card_step(
                                    ui,
                                    strip_rect,
                                    changes_win_id.with("wheel"),
                                    changes_win.hidden_left > 0,
                                    changes_win.hidden_right > 0,
                                );
                                if wheel_step > 0 {
                                    next_changes_start = Some(
                                        changes_win.start_idx.saturating_add(wheel_step as usize),
                                    );
                                } else if wheel_step < 0 {
                                    next_changes_start = Some(
                                        changes_win
                                            .start_idx
                                            .saturating_sub(wheel_step.unsigned_abs()),
                                    );
                                }
                                if let Some(ns) = next_changes_start {
                                    ui.ctx().data_mut(|d| d.insert_temp(changes_win_id, ns));
                                    if ns != changes_win.start_idx {
                                        ui.ctx().request_repaint();
                                    }
                                }
                            }
                        },
                    );
                }
            },
        );

        if toggle_changes_collapsed {
            set_latest_changes_collapsed(ui.ctx(), !changes_collapsed);
            ui.ctx().request_repaint();
        }
        for (pid, inter) in card_interactions {
            apply_mind_card_interaction(&pid, inter, view, state, focus, actions, Some(output));
        }
        if jump_to_sequence {
            state.mode = DockMode::DeltaSequence;
        }
        if let Some(rev_id) = output.select_revision {
            state.selected_delta_rev = Some(rev_id);
        }
        return;
    }

    // Expanded unified view: up to 4-col vertical grid so live personas stay >= 220px wide!
    if in_central_panel {
        let gap_x = 8.0_f32;
        let cols: usize = if visible.len() >= 4 && avail_w >= 916.0_f32 {
            4
        } else if visible.len() >= 3 && avail_w >= 686.0_f32 {
            3
        } else if visible.len() >= 2 && avail_w >= 456.0_f32 {
            2
        } else {
            1
        };
        let row_count = visible.len().div_ceil(cols.max(1)).max(1);
        let card_h = if latest_entries.is_empty() {
            expanded_mind_card_height(avail_h, row_count)
        } else {
            expanded_mind_card_height((avail_h - 216.0_f32).max(320.0_f32), row_count)
        };
        let mind_card_w = if cols == 1 {
            (avail_w - 10.0_f32).clamp(220.0_f32, 680.0_f32)
        } else {
            ((avail_w - 10.0_f32 - gap_x * cols.saturating_sub(1) as f32) / cols as f32)
                .floor()
                .max(220.0_f32)
        };
        let delta_cols: usize = if avail_w >= 860.0_f32 {
            3
        } else if avail_w >= 540.0_f32 {
            2
        } else {
            1
        };
        let delta_card_w = ((avail_w - 10.0_f32 - gap_x * delta_cols.saturating_sub(1) as f32)
            / delta_cols.max(1) as f32)
            .clamp(180.0_f32, 360.0_f32);
        let delta_card_h = 176.0_f32;
        let unified_vnudge_id = egui::Id::new("stage-live-unified-expanded-vnudge");
        let unified_voff_id = egui::Id::new("stage-live-unified-expanded-voff");
        let prev_voff = ui
            .ctx()
            .data(|d| d.get_temp::<f32>(unified_voff_id).unwrap_or(0.0_f32));
        let row_stride_y = card_h + 8.0_f32;
        let hidden_live_below = if live_n > 0 {
            let vis_bottom = prev_voff + avail_h;
            visible
                .iter()
                .enumerate()
                .filter(|&(idx, pr)| {
                    let row = idx / cols.max(1);
                    pr.state.is_live()
                        && (row as f32) * row_stride_y + card_h * 0.78_f32 > vis_bottom
                })
                .count()
        } else {
            0
        };
        let mut scroll_h = avail_h;
        if hidden_live_below > 0 {
            egui::Sides::new()
                .height(18.0_f32)
                .spacing(6.0_f32)
                .shrink_left()
                .show(
                    ui,
                    |ui| {
                        let lbl = format!("LIVE MINDS · {}", visible.len());
                        ui.label(
                            design::mono_bold(lbl, 9.5_f32)
                                .extra_letter_spacing(0.8_f32)
                                .color(p.ink_on(TEAL, bg)),
                        );
                    },
                    |ui| {
                        if paint_live_overflow_header_pill(ui, hidden_live_below, p, dark) {
                            ui.ctx().data_mut(|d| {
                                d.insert_temp(unified_vnudge_id, prev_voff + row_stride_y);
                            });
                            ui.ctx().request_repaint();
                        }
                    },
                );
            ui.add_space(4.0_f32);
            scroll_h = ui.available_height().max(80.0_f32);
        }

        let mut unified_vscroll = egui::ScrollArea::vertical()
            .id_salt("stage-live-unified-expanded-vscroll")
            .max_height(scroll_h)
            .auto_shrink([false, false]);
        if let Some(off) = ui
            .ctx()
            .data_mut(|d| d.remove_temp::<f32>(unified_vnudge_id))
        {
            unified_vscroll = unified_vscroll.vertical_scroll_offset(off);
        }
        let unified_vout = unified_vscroll.show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0_f32;
                for chunk in visible.chunks(cols.max(1)) {
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap_x;
                        for &person in chunk {
                            let pred = Rect::from_min_size(
                                ui.cursor().min,
                                vec2(mind_card_w, card_h),
                            );
                            let eff_work = view.scope_work.or(person.work.as_deref());
                            let p_rev = if ui.is_rect_visible(pred) {
                                latest_scoped_for_persona(ledger, &person.id, eff_work)
                            } else {
                                None
                            };
                            let rev_cnt =
                                scoped_persona_revision_count(ledger, &person.id, eff_work);
                            let pref = state.card_strip_pref.get(&person.id).copied();
                            let inter = paint_mind_card_with_delta(
                                ui,
                                view,
                                person,
                                state.trace(&person.id),
                                p_rev,
                                rev_cnt,
                                Some(delta_service),
                                pref,
                                shared_pause_reason,
                                mind_card_w,
                                card_h,
                                true,
                                time,
                                now_unix,
                                focus,
                                p,
                                dark,
                            );
                            card_interactions.push((person.id.clone(), inter));
                        }
                    });
                }

                if !latest_entries.is_empty() {
                    if !visible.is_empty() {
                        ui.add_space(4.0_f32);
                    }
                    ui.label(
                        design::mono_bold(
                            format!("LATEST CHANGES · {latest_changes_count}"),
                            9.5_f32,
                        )
                        .extra_letter_spacing(0.8_f32)
                        .color(p.ink_on(p.amber, bg)),
                    );
                    let total_delta_rows = latest_entries.len().div_ceil(delta_cols.max(1));
                    let delta_grid_h = ((total_delta_rows as f32) * (delta_card_h + 8.0_f32))
                        .min(scroll_h.max(200.0_f32));
                    ui.scope(|ui| {
                        ui.spacing_mut().item_spacing.y = 8.0_f32;
                        egui::ScrollArea::vertical()
                            .id_salt("stage-live-unified-delta-rows")
                            .max_height(delta_grid_h)
                            .auto_shrink([false, true])
                            .show_rows(ui, delta_card_h, total_delta_rows, |ui, row_range| {
                                for row_idx in row_range {
                                    let start = row_idx.saturating_mul(delta_cols.max(1));
                                    let end =
                                        (start + delta_cols.max(1)).min(latest_entries.len());
                                    if start >= end {
                                        continue;
                                    }
                                    ui.horizontal_top(|ui| {
                                        ui.spacing_mut().item_spacing.x = gap_x;
                                        for &entry in &latest_entries[start..end] {
                                            if let Some(card) =
                                                resolve_latest_change_card(ledger, entry)
                                            {
                                                paint_latest_change_card(
                                                    ui,
                                                    view,
                                                    &card,
                                                    delta_service,
                                                    card.is_selected(active_selected_rev),
                                                    delta_card_w,
                                                    delta_card_h,
                                                    now_unix,
                                                    focus,
                                                    output,
                                                    p,
                                                    dark,
                                                );
                                            }
                                        }
                                    });
                                }
                            });
                    });
                }
            });
        ui.ctx().data_mut(|d| {
            d.insert_temp(unified_voff_id, unified_vout.state.offset.y);
        });

        for (pid, inter) in card_interactions {
            apply_mind_card_interaction(&pid, inter, view, state, focus, actions, Some(output));
        }
        if let Some(rev_id) = output.select_revision {
            state.selected_delta_rev = Some(rev_id);
        }
        return;
    }

    // Unified horizontal gallery (Docked mode when avail_w < 960px or only one side has items)
    let card_gap = 8.0_f32;
    let edge_pad = 2.0_f32;
    let total_cards = visible.len().saturating_add(latest_entries.len());
    let single_max = if latest_entries.is_empty() {
        560.0_f32
    } else {
        404.0_f32
    };
    let unified_min_w = 220.0_f32;
    let unified_win_id = egui::Id::new((
        "stage-live-unified-start",
        view.scope_work,
        state.filter_live_only,
    ));
    let unified_saved_start = ui
        .ctx()
        .data(|d| d.get_temp::<usize>(unified_win_id).unwrap_or(0));
    let unified_win = solve_whole_card_window(WholeCardWindowSpec {
        total: total_cards,
        avail_w,
        desired_start: unified_saved_start,
        anchor_to_end: false,
        min_card_w: unified_min_w,
        max_card_w: single_max,
        gap: card_gap,
        edge_pad_x: edge_pad,
        left_rail_w: 0.0_f32,
        right_rail_w: 0.0_f32,
    });
    let mut next_unified_start: Option<usize> =
        (unified_win.start_idx != unified_saved_start).then_some(unified_win.start_idx);
    let unified_vis_end = unified_win
        .start_idx
        .saturating_add(unified_win.visible_count)
        .min(total_cards);
    let hidden_live_right = visible
        .iter()
        .enumerate()
        .filter(|&(i, pr)| pr.state.is_live() && i >= unified_vis_end)
        .count();

    if unified_win.hidden_left > 0 || unified_win.hidden_right > 0 || shared_pause.is_some() {
        let nav_tone = if visible.is_empty() {
            p.amber
        } else if any_live {
            TEAL
        } else {
            p.accent
        };
        let hdr_title = if visible.is_empty() {
            format!("LATEST CHANGES · {latest_changes_count}")
        } else if latest_entries.is_empty() {
            if any_live {
                format!("LIVE MINDS · {}", visible.len())
            } else {
                format!("MINDS · {}", visible.len())
            }
        } else if any_live {
            format!("LIVE ({}) · CHANGES ({latest_changes_count})", visible.len())
        } else {
            format!("MINDS ({}) · CHANGES ({latest_changes_count})", visible.len())
        };
        egui::Sides::new()
            .height(16.0_f32)
            .spacing(6.0_f32)
            .shrink_left()
            .show(
                ui,
                |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                    ui.label(
                        design::mono_bold(hdr_title, 9.5_f32)
                            .extra_letter_spacing(0.8_f32)
                            .color(if visible.is_empty() {
                                p.ink_on(p.amber, bg)
                            } else if any_live {
                                p.ink_on(TEAL, bg)
                            } else {
                                p.muted
                            }),
                    );
                    if let Some((reason, ts)) = shared_pause {
                        paint_shared_pause_pill(ui, reason, ts, view.root, p, dark);
                    }
                },
                |ui| {
                    ui.spacing_mut().item_spacing.x = 4.0_f32;
                    if unified_win.hidden_right > 0 {
                        let r_lbl = if hidden_live_right > 0 {
                            format!("+{hidden_live_right} live ›")
                        } else if avail_w < 380.0_f32 {
                            format!("+{} ›", unified_win.hidden_right)
                        } else {
                            format!("+{} more ›", unified_win.hidden_right)
                        };
                        if paint_header_overflow_nav_pill(
                            ui,
                            &r_lbl,
                            nav_tone,
                            "Show next cards",
                            p,
                            dark,
                        ) {
                            next_unified_start = Some(
                                unified_win
                                    .start_idx
                                    .saturating_add(unified_win.visible_count.max(1)),
                            );
                        }
                    }
                    if unified_win.hidden_left > 0 {
                        let l_lbl = if avail_w < 340.0_f32 {
                            "‹".to_owned()
                        } else {
                            format!("‹ +{}", unified_win.hidden_left)
                        };
                        if paint_header_overflow_nav_pill(
                            ui,
                            &l_lbl,
                            nav_tone,
                            "Show previous cards",
                            p,
                            dark,
                        ) {
                            next_unified_start = Some(
                                unified_win
                                    .start_idx
                                    .saturating_sub(unified_win.visible_count.max(1)),
                            );
                        }
                    }
                },
            );
        ui.add_space(2.0_f32);
    }

    let strip_h = ui.available_height().max(1.0_f32);
    let card_h = (strip_h - 1.0_f32).max(80.0_f32).min(strip_h);
    let card_w = unified_win.card_w;
    let strip_rect = Rect::from_min_size(ui.cursor().min, vec2(avail_w, strip_h));

    ui.allocate_ui_with_layout(
        vec2(avail_w, strip_h),
        egui::Layout::left_to_right(Align::Min),
        |ui| {
            ui.set_width(avail_w);
            ui.set_min_height(strip_h);
            ui.set_max_height(strip_h);
            ui.spacing_mut().item_spacing.x = 0.0_f32;
            ui.add_space(edge_pad);
            for (slot_i, item_idx) in (unified_win.start_idx..unified_vis_end).enumerate() {
                if slot_i > 0 {
                    ui.add_space(card_gap);
                }
                if item_idx < visible.len() {
                    let person = visible[item_idx];
                    let eff_work = view.scope_work.or(person.work.as_deref());
                    let p_rev = latest_scoped_for_persona(ledger, &person.id, eff_work);
                    let rev_cnt = scoped_persona_revision_count(ledger, &person.id, eff_work);
                    let pref = state.card_strip_pref.get(&person.id).copied();
                    let inter = paint_mind_card_with_delta(
                        ui,
                        view,
                        person,
                        state.trace(&person.id),
                        p_rev,
                        rev_cnt,
                        Some(delta_service),
                        pref,
                        shared_pause_reason,
                        card_w,
                        card_h,
                        card_h >= 210.0_f32,
                        time,
                        now_unix,
                        focus,
                        p,
                        dark,
                    );
                    card_interactions.push((person.id.clone(), inter));
                } else if let Some(&entry) = latest_entries.get(item_idx - visible.len()) {
                    if let Some(card) = resolve_latest_change_card(ledger, entry) {
                        paint_latest_change_card(
                            ui,
                            view,
                            &card,
                            delta_service,
                            card.is_selected(active_selected_rev),
                            card_w,
                            card_h,
                            now_unix,
                            focus,
                            output,
                            p,
                            dark,
                        );
                    }
                }
            }
        },
    );

    let wheel_step = consume_hwheel_card_step(
        ui,
        strip_rect,
        unified_win_id.with("wheel"),
        unified_win.hidden_left > 0,
        unified_win.hidden_right > 0,
    );
    if wheel_step > 0 {
        next_unified_start = Some(unified_win.start_idx.saturating_add(wheel_step as usize));
    } else if wheel_step < 0 {
        next_unified_start = Some(
            unified_win
                .start_idx
                .saturating_sub(wheel_step.unsigned_abs()),
        );
    }
    if let Some(ns) = next_unified_start {
        ui.ctx().data_mut(|d| d.insert_temp(unified_win_id, ns));
        if ns != unified_win.start_idx {
            ui.ctx().request_repaint();
        }
    }

    for (pid, inter) in card_interactions {
        apply_mind_card_interaction(&pid, inter, view, state, focus, actions, Some(output));
    }
    if let Some(rev_id) = output.select_revision {
        state.selected_delta_rev = Some(rev_id);
    }
}

pub(crate) struct HScrollOverflowSpec {
    pub viewport: Rect,
    pub offset_x: f32,
    pub content_w: f32,
    pub item_count: usize,
    pub card_w: f32,
    pub gap: f32,
    pub edge_pad_x: f32,
    pub nudge_id: egui::Id,
    pub tone: Color32,
    pub bg: Color32,
    /// When set, anchors the `‹ +N` / `+N ›` pills cleanly inside the top timeline/connector
    /// lane of height `lane_h` with an opaque lane backing so card body text is never overlapped.
    pub top_lane_h: Option<f32>,
}

/// Paint smooth left/right edge fades and interactive `‹ +N` / `+N more ›` overflow
/// affordances over a horizontal card `ScrollArea` whenever cards extend beyond the viewport.
pub(crate) fn paint_hscroll_overflow_controls(
    ui: &mut Ui,
    spec: HScrollOverflowSpec,
    p: theme::Palette,
    dark: bool,
) {
    paint_hscroll_overflow_controls_labeled(ui, spec, None, p, dark);
}

fn paint_hscroll_overflow_controls_labeled(
    ui: &mut Ui,
    spec: HScrollOverflowSpec,
    right_override_label: Option<&str>,
    p: theme::Palette,
    dark: bool,
) {
    let viewport = spec.viewport;
    if !viewport.is_finite()
        || !viewport.is_positive()
        || viewport.width() < 48.0_f32
        || viewport.height() < 24.0_f32
        || !spec.content_w.is_finite()
        || !spec.offset_x.is_finite()
    {
        return;
    }
    let max_offset = (spec.content_w - viewport.width()).max(0.0_f32);
    if max_offset <= 2.0_f32 {
        return;
    }

    let stride = (spec.card_w + spec.gap).max(1.0_f32);
    let can_scroll_left = spec.offset_x > 6.0_f32;
    let vis_right = spec.offset_x + viewport.width();
    let hidden_right = (0..spec.item_count)
        .filter(|&i| {
            spec.edge_pad_x + (i as f32) * stride + spec.card_w * 0.78_f32 > vis_right
        })
        .count();
    let can_scroll_right =
        spec.offset_x < max_offset - 6.0_f32 && (hidden_right > 0 || right_override_label.is_some());
    let edge_fade_w = if spec.top_lane_h.is_some() {
        24.0_f32
    } else {
        48.0_f32
    };

    if can_scroll_left {
        paint_edge_fade(ui, viewport, spec.bg, true, edge_fade_w);
        let hidden_left = (0..spec.item_count)
            .filter(|&i| {
                spec.edge_pad_x + (i as f32) * stride + spec.card_w * 0.35_f32 < spec.offset_x
            })
            .count()
            .max(1);
        let label = format!("‹ +{hidden_left}");
        if paint_overflow_nudge_pill(
            ui,
            viewport,
            true,
            &label,
            spec.tone,
            spec.bg,
            spec.top_lane_h,
            spec.nudge_id.with("left"),
            "Scroll left to earlier cards",
            p,
            dark,
        ) {
            let raw_next = spec.offset_x - stride;
            let next_off = if raw_next < 28.0_f32 { 0.0_f32 } else { raw_next };
            ui.ctx()
                .data_mut(|d| d.insert_temp(spec.nudge_id, next_off));
            ui.ctx().request_repaint();
        }
    }

    if can_scroll_right {
        paint_edge_fade(ui, viewport, spec.bg, false, edge_fade_w);
        let label = if let Some(override_lbl) = right_override_label {
            override_lbl.to_owned()
        } else if viewport.width() < 220.0_f32 {
            format!("+{hidden_right} ›")
        } else {
            format!("+{hidden_right} more ›")
        };
        let tip = if right_override_label.is_some() {
            "Scroll right to see more live personas"
        } else {
            "Scroll right to see more cards"
        };
        if paint_overflow_nudge_pill(
            ui,
            viewport,
            false,
            &label,
            spec.tone,
            spec.bg,
            spec.top_lane_h,
            spec.nudge_id.with("right"),
            tip,
            p,
            dark,
        ) {
            let raw_next = spec.offset_x + stride;
            let next_off = if max_offset - raw_next < 36.0_f32 {
                max_offset
            } else {
                raw_next.min(max_offset)
            };
            ui.ctx()
                .data_mut(|d| d.insert_temp(spec.nudge_id, next_off));
            ui.ctx().request_repaint();
        }
    }
}

fn paint_edge_fade(ui: &Ui, viewport: Rect, bg: Color32, is_left: bool, max_fade_w: f32) {
    if !viewport.is_finite() || !viewport.is_positive() || !max_fade_w.is_finite() {
        return;
    }
    let fade_w = max_fade_w.min(viewport.width() * 0.24_f32);
    if fade_w < 6.0_f32 || viewport.height() < 6.0_f32 {
        return;
    }
    // Egui's ScrollArea expands its content clip rect by `clip_rect_margin` (~3pt = 6px),
    // so scrolled card strokes can poke past the viewport edge at 100% alpha. Paint a solid
    // `bg` cap over the overhang immediately outside the fade so the edge terminates cleanly.
    let margin = ui.visuals().clip_rect_margin.max(3.0_f32) + 1.0_f32;
    let solid_bg = Color32::from_rgb(bg.r(), bg.g(), bg.b());
    let (fade_rect, cap_rect, left_col, right_col) = if is_left {
        (
            Rect::from_min_max(
                pos2(viewport.left(), viewport.top() - margin),
                pos2(viewport.left() + fade_w, viewport.bottom() + margin),
            ),
            Rect::from_min_max(
                pos2(viewport.left() - margin, viewport.top() - margin),
                pos2(viewport.left(), viewport.bottom() + margin),
            ),
            solid_bg,
            Color32::TRANSPARENT,
        )
    } else {
        (
            Rect::from_min_max(
                pos2(viewport.right() - fade_w, viewport.top() - margin),
                pos2(viewport.right(), viewport.bottom() + margin),
            ),
            Rect::from_min_max(
                pos2(viewport.right(), viewport.top() - margin),
                pos2(viewport.right() + margin, viewport.bottom() + margin),
            ),
            Color32::TRANSPARENT,
            solid_bg,
        )
    };
    let extended_clip = Rect::from_min_max(
        pos2(viewport.left() - margin, viewport.top() - margin),
        pos2(viewport.right() + margin, viewport.bottom() + margin),
    );
    let painter = ui.painter().with_clip_rect(extended_clip.intersect(ui.clip_rect()));
    design::paint_pooled_mesh(&painter, 4, 2, |mesh| {
        mesh.colored_vertex(fade_rect.left_top(), left_col);
        mesh.colored_vertex(fade_rect.right_top(), right_col);
        mesh.colored_vertex(fade_rect.right_bottom(), right_col);
        mesh.colored_vertex(fade_rect.left_bottom(), left_col);
        mesh.add_triangle(0, 1, 2);
        mesh.add_triangle(0, 2, 3);
    });
    painter.rect_filled(cap_rect, CornerRadius::ZERO, solid_bg);
}

#[allow(clippy::too_many_arguments)]
fn paint_overflow_nudge_pill(
    ui: &mut Ui,
    viewport: Rect,
    is_left: bool,
    label: &str,
    tone: Color32,
    bg: Color32,
    top_lane_h: Option<f32>,
    id: egui::Id,
    tip: &str,
    p: theme::Palette,
    dark: bool,
) -> bool {
    if !viewport.is_finite()
        || !viewport.is_positive()
        || top_lane_h.is_some_and(|h| !h.is_finite())
    {
        return false;
    }
    let font_sz = if top_lane_h.is_some() { 9.5_f32 } else { 9.8_f32 };
    let galley = WidgetText::from(design::mono_bold(label, font_sz)).into_galley(
        ui,
        Some(TextWrapMode::Extend),
        f32::INFINITY,
        TextStyle::Small,
    );
    let gsz = galley.size();
    let pill_w = (gsz.x + 14.0_f32).ceil();
    let (pill_h, x, y) = if let Some(lane_h) = top_lane_h {
        let ph = (lane_h - 1.0_f32).clamp(16.0_f32, 19.0_f32);
        let px = if is_left {
            viewport.left() + 2.0_f32
        } else {
            (viewport.right() - pill_w - 2.0_f32).max(viewport.left() + 2.0_f32)
        };
        let py = viewport.top() + (lane_h - ph) * 0.5_f32;
        (ph, px, py)
    } else {
        let ph = 21.0_f32;
        let px = if is_left {
            viewport.left() + 6.0_f32
        } else {
            (viewport.right() - pill_w - 6.0_f32).max(viewport.left() + 4.0_f32)
        };
        let py = (viewport.center().y - ph * 0.5_f32).clamp(
            viewport.top() + 4.0_f32,
            (viewport.bottom() - ph - 4.0_f32).max(viewport.top() + 4.0_f32),
        );
        (ph, px, py)
    };
    let rect = Rect::from_min_size(pos2(x, y), vec2(pill_w, pill_h));
    let resp = ui
        .interact(rect, id, Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text(tip);
    let hovered = resp.hovered();
    let raw_fill = p.panel.lerp_to_gamma(
        tone,
        if hovered {
            if dark { 0.28_f32 } else { 0.18_f32 }
        } else if dark {
            0.18_f32
        } else {
            0.11_f32
        },
    );
    let base_fill = Color32::from_rgb(raw_fill.r(), raw_fill.g(), raw_fill.b());
    let ink = p.ink_on(tone, base_fill);
    let border = if hovered {
        ink.gamma_multiply(0.85_f32)
    } else {
        p.border_for(tone)
    };
    let solid_bg = Color32::from_rgb(bg.r(), bg.g(), bg.b());
    let painter = ui.painter().with_clip_rect(viewport.expand(4.0_f32).intersect(ui.clip_rect()));

    if let Some(lane_h) = top_lane_h {
        // Opaque backing + smooth feather fade confined strictly to the top timeline lane
        // so scrolled `#N · HH:MM` labels never clash with the pill and card text below is untouched.
        let lane_top = viewport.top() - 1.0_f32;
        let lane_bot = (viewport.top() + lane_h + 1.0_f32).min(viewport.bottom());
        let feather_w = 18.0_f32;
        let (solid_r, fade_r, l_col, r_col) = if is_left {
            let s_right = (rect.right() + 4.0_f32).min(viewport.right());
            (
                Rect::from_min_max(pos2(viewport.left() - 2.0_f32, lane_top), pos2(s_right, lane_bot)),
                Rect::from_min_max(
                    pos2(s_right, lane_top),
                    pos2((s_right + feather_w).min(viewport.right()), lane_bot),
                ),
                solid_bg,
                Color32::TRANSPARENT,
            )
        } else {
            let s_left = (rect.left() - 4.0_f32).max(viewport.left());
            (
                Rect::from_min_max(pos2(s_left, lane_top), pos2(viewport.right() + 2.0_f32, lane_bot)),
                Rect::from_min_max(
                    pos2((s_left - feather_w).max(viewport.left()), lane_top),
                    pos2(s_left, lane_bot),
                ),
                Color32::TRANSPARENT,
                solid_bg,
            )
        };
        if solid_r.is_finite() && solid_r.is_positive() {
            painter.rect_filled(solid_r, CornerRadius::ZERO, solid_bg);
        }
        if fade_r.is_finite() && fade_r.is_positive() && fade_r.width() >= 2.0_f32 {
            design::paint_pooled_mesh(&painter, 4, 2, |mesh| {
                mesh.colored_vertex(fade_r.left_top(), l_col);
                mesh.colored_vertex(fade_r.right_top(), r_col);
                mesh.colored_vertex(fade_r.right_bottom(), r_col);
                mesh.colored_vertex(fade_r.left_bottom(), l_col);
                mesh.add_triangle(0, 1, 2);
                mesh.add_triangle(0, 2, 3);
            });
        }
    } else {
        // Opaque backdrop cushion around floating pill so underlying card text never collides with borders.
        painter.rect_filled(rect.expand(2.5_f32), CornerRadius::same(12), solid_bg);
        painter.add(p.shadow().as_shape(rect, CornerRadius::same(10)));
    }

    let radius = if top_lane_h.is_some() { 9 } else { 10 };
    painter.rect(
        rect,
        CornerRadius::same(radius),
        base_fill,
        Stroke::new(if hovered { 1.15_f32 } else { 0.95_f32 }, border),
        StrokeKind::Inside,
    );
    painter.galley(
        pos2(rect.center().x - gsz.x * 0.5_f32, rect.center().y - gsz.y * 0.5_f32),
        galley,
        ink,
    );
    resp.clicked()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::delta::FileSnapshotRef;
    use std::sync::Arc;

    fn sample_revision(
        id: u64,
        path: &str,
        kind: ChangeKind,
        prev_bytes: Option<u64>,
        curr_bytes: Option<u64>,
    ) -> FileRevision {
        FileRevision {
            id,
            created: 1_700_000_000 + id as i64,
            sort_order: id as i64,
            persona_id: "ada".to_owned(),
            content_author: "ada".to_owned(),
            work_id: "work:1".to_owned(),
            source: RevisionSource::Workspace {
                tool: "file.write".to_owned(),
                path_rev: 1,
                replacements: None,
            },
            change_kind: kind,
            previous: prev_bytes.map(|b| FileSnapshotRef {
                path: path.to_owned(),
                blob_digest: format!("prev-{id}"),
                bytes: Some(b),
                media: "text/plain".to_owned(),
                reference: format!("object:prev-{id}"),
            }),
            current: FileSnapshotRef {
                path: path.to_owned(),
                blob_digest: format!("curr-{id}"),
                bytes: curr_bytes,
                media: "text/plain".to_owned(),
                reference: format!("object:curr-{id}"),
            },
            description: String::new(),
            delivery_refs: Vec::new(),
        }
    }

    #[test]
    fn latest_changes_cache_tracks_noop_and_invalidates_without_expect() {
        let mut cache: Option<LatestChangesCache> = None;

        // 1. Empty ledger -> not all-noop, empty entries.
        let empty = FileRevisionLedger::default();
        assert!(!refresh_latest_changes_cache(&mut cache, None, &empty));
        assert!(cache.as_ref().is_some_and(|c| c.entries.is_empty() && !c.all_changes_noop));

        // 2. Metadata-only / 0-byte noop revisions -> `all_changes_noop == true`.
        let noop_ledger = FileRevisionLedger {
            generation: 2,
            revisions: Arc::new(vec![
                sample_revision(1, "notes.md", ChangeKind::MetadataOnly, Some(100), Some(100)),
                sample_revision(2, "spec.md", ChangeKind::Modified, Some(256), Some(256)),
            ]),
            ..Default::default()
        };
        assert!(refresh_latest_changes_cache(&mut cache, None, &noop_ledger));
        assert!(cache
            .as_ref()
            .is_some_and(|c| c.entries.len() == 2 && c.all_changes_noop));

        // Cache hit on identical generation/length/scope reuses folded `all_changes_noop`.
        assert!(refresh_latest_changes_cache(&mut cache, None, &noop_ledger));

        // 3. Adding a real content change invalidates cache and flips `all_changes_noop == false`.
        let real_ledger = FileRevisionLedger {
            generation: 3,
            revisions: Arc::new(vec![
                sample_revision(1, "notes.md", ChangeKind::MetadataOnly, Some(100), Some(100)),
                sample_revision(3, "report.md", ChangeKind::Modified, Some(100), Some(420)),
            ]),
            ..Default::default()
        };
        assert!(!refresh_latest_changes_cache(&mut cache, None, &real_ledger));
        assert!(cache
            .as_ref()
            .is_some_and(|c| c.entries.len() == 2 && !c.all_changes_noop && c.entries[0].rev_id == 3));
    }

    #[test]
    fn compute_hwheel_step_guards_non_finite_and_uses_o1_math() {
        assert_eq!(compute_hwheel_step(0.0, f32::NAN, true, true), (0, 0.0));
        assert_eq!(compute_hwheel_step(10.0, f32::INFINITY, true, true), (0, 10.0));
        assert_eq!(compute_hwheel_step(f32::NAN, -72.0, true, true), (2, 0.0));

        // Huge finite delta must complete in O(1) and clamp cleanly.
        let (big_step, big_acc) = compute_hwheel_step(0.0, -1.0e30_f32, true, true);
        assert_eq!(big_step, 1024);
        assert!(big_acc.is_finite());

        // Exact stepping and remainder accumulation.
        let (s1, a1) = compute_hwheel_step(0.0, -75.0, true, true);
        assert_eq!(s1, 2);
        assert!((a1 - 3.0).abs() < 1e-4);

        let (s2, a2) = compute_hwheel_step(0.0, 75.0, true, true);
        assert_eq!(s2, -2);
        assert!((a2 + 3.0).abs() < 1e-4);

        // Residual clamps to 0 at blocked edge.
        let (s3, a3) = compute_hwheel_step(0.0, -20.0, true, false);
        assert_eq!(s3, 0);
        assert_eq!(a3, 0.0);
    }

    #[test]
    fn solve_whole_card_window_maintains_count_invariant() {
        for total in [0usize, 1, 3, 8] {
            for desired in [0usize, 2, 7] {
                for anchor_to_end in [false, true] {
                    let win = solve_whole_card_window(WholeCardWindowSpec {
                        total,
                        avail_w: 640.0,
                        desired_start: desired,
                        anchor_to_end,
                        min_card_w: 200.0,
                        max_card_w: 320.0,
                        gap: 8.0,
                        edge_pad_x: 2.0,
                        left_rail_w: 50.0,
                        right_rail_w: 50.0,
                    });
                    assert_eq!(
                        win.visible_count + win.hidden_left + win.hidden_right,
                        total
                    );
                }
            }
        }
    }
}
