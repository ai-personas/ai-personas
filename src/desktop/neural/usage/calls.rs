//! Virtualized call receipts list, unified token legend, filter bar,
//! precomputed aligned token mix bars, and expandable call inspection pane.

use super::super::{
    card, counted, design, excerpt, number, persona_color, s, theme, time_label, title, Icon,
    PURPLE, TEAL,
};
use super::{
    stats::{
        call_kind, call_kind_pill_label, call_mode_label, connection, counted_value, format_ms,
        human_bytes, persona_name, reasoning_note, value, ActivityStats, CallBarMix, CallKind,
        PersonaIndex,
    },
    view::{quiet_chip, quiet_chip_resp},
};
use eframe::egui::{self, Color32, CornerRadius, Rect, RichText, Stroke, Ui};
use serde_json::Value;
use std::collections::BTreeMap;

const MAX_PREFIX_DIRTY_REPAINTS: u8 = 2;

#[derive(Default)]
pub(super) struct CallFilterCache {
    report_ptr: usize,
    call_len: usize,
    gaps_only: bool,
    query_lower: String,
    /// Filtered call indices in display order (newest first).
    indices: Vec<usize>,
    layout_width_bucket: i32,
    layout_selected: Option<String>,
    heights: Vec<f32>,
    prefix_y: Vec<f32>,
    prefix_dirty: bool,
    /// `(anchor_w_bucket, rows_len, vis_start, vis_end)` epoch for bounding consecutive
    /// `prefix_dirty` repaints without latching scroll convergence or slow resize drags.
    prefix_retry_epoch: Option<(i32, usize, usize, usize)>,
    prefix_retry_frame: u64,
    prefix_retry_streak: u8,
}

fn rebuild_prefix_y(heights: &[f32], prefix_y: &mut Vec<f32>) {
    prefix_y.clear();
    prefix_y.reserve(heights.len() + 1);
    let mut y = 0.0_f32;
    prefix_y.push(y);
    for &h in heights {
        y += h;
        prefix_y.push(y);
    }
}

fn estimate_receipt_row_height(
    call: &Value,
    wide_table: bool,
    expanded: bool,
    has_divider: bool,
) -> f32 {
    let mut h = if wide_table { 32.0_f32 } else { 54.0_f32 };
    if has_divider {
        h += 5.0_f32;
    }
    if expanded {
        let sources_n = call["sources"].as_array().map_or(0, Vec::len);
        let images_n = call["images"].as_array().map_or(0, Vec::len);
        h += 140.0_f32 + ((sources_n + images_n) as f32) * 20.0_f32;
    }
    let evidence = s(call, "input_evidence");
    if evidence != "verified_completed_input" && evidence != "pending_verification" {
        h += 24.0_f32;
    }
    for key in ["receipt_problem", "input_problem"] {
        if call[key].is_string() {
            h += 38.0_f32;
        }
    }
    h
}

fn call_kind_badge(call: &Value) -> (&'static str, Color32) {
    let label = call_kind_pill_label(call);
    let tone = match call_kind(call) {
        CallKind::OrdinaryTurn => TEAL,
        CallKind::BirthInit => theme::BLUE,
        CallKind::BlindTwin => PURPLE,
    };
    (label, tone)
}

fn call_state_badge(call: &Value, p: theme::Palette) -> (String, Color32) {
    let state = s(call, "state");
    let is_abandoned =
        call["is_abandoned"].as_bool().unwrap_or(false) || state == "abandoned_preparation";
    let abandoned_tone = p.amber.lerp_to_gamma(p.muted, 0.25);
    match state {
        "abandoned_preparation" => ("ABANDONED".to_owned(), abandoned_tone),
        "completed" | "accepted" | "recorded" => ("Accepted".to_owned(), theme::GREEN),
        "probe_complete" | "probe_completed" => ("Rehearsal complete".to_owned(), theme::GREEN),
        "provider_failed" | "failed" | "error" | "probe_failed" => {
            let http = call["http_status"].as_u64();
            let is_dc = call["is_colab_disconnect"].as_bool().unwrap_or(false) || http == Some(502);
            let is_vel_pacing = call["is_local_acp_velocity_pacing"]
                .as_bool()
                .unwrap_or(false);
            let is_pacing = is_vel_pacing
                || call["is_local_acp_pacing"].as_bool().unwrap_or(false);
            if is_vel_pacing {
                ("ToS pacing".to_owned(), p.muted)
            } else if is_pacing {
                ("ACP pacing".to_owned(), p.muted)
            } else if is_dc {
                ("502 disconnect".to_owned(), p.amber)
            } else if http == Some(429) {
                ("429 rate limit".to_owned(), theme::CORAL)
            } else {
                ("Provider failed".to_owned(), theme::CORAL)
            }
        }
        "rejected" | "probe_invalid" => ("Rejected".to_owned(), p.amber),
        "probe_canceled" | "canceled_response" => ("Canceled".to_owned(), p.muted),
        "interrupted" => ("Interrupted".to_owned(), p.amber),
        "unverified_response" | "uncertain" => ("Unverified".to_owned(), p.amber),
        _ if is_abandoned => ("ABANDONED".to_owned(), abandoned_tone),
        "probe_dispatched" | "probe_prepared" => ("Blind Twin LIVE".to_owned(), theme::ACCENT),
        "running" | "dispatched" | "pending" | "prepared" | "responded" => {
            ("LIVE".to_owned(), theme::ACCENT)
        }
        _ => (title(state), p.muted),
    }
}

fn table_cell(
    ui: &mut Ui,
    width: f32,
    height: f32,
    layout: egui::Layout,
    add_contents: impl FnOnce(&mut Ui),
) {
    let (_, cell_rect) = ui.allocate_space(egui::vec2(width, height));
    let mut child = ui.new_child(egui::UiBuilder::new().max_rect(cell_rect).layout(layout));
    child.set_clip_rect(ui.clip_rect().intersect(cell_rect));
    add_contents(&mut child);
}

fn paint_call_row_tooltip(ui: &mut Ui, id: &str, call: &Value, chartable: bool) {
    let usage = &call["usage"];
    if chartable {
        let reasoning = reasoning_note(&usage["reasoning_tokens"])
            .map(|n| format!(" ({n})"))
            .unwrap_or_default();
        ui.label(format!(
            "{id}\n{}, including {} cached · {}{reasoning}\nClick to inspect details",
            counted_value(&usage["input_tokens"], "input token", "input tokens"),
            value(&usage["cached_input_tokens"]),
            counted_value(&usage["output_tokens"], "output token", "output tokens"),
        ));
    } else if s(call, "state") == "abandoned_preparation"
        || call["is_abandoned"].as_bool().unwrap_or(false)
    {
        ui.label(format!(
            "{id}\nAbandoned before provider completion (no token usage)\nClick to inspect details"
        ));
    } else if call["is_local_acp_velocity_pacing"].as_bool().unwrap_or(false) {
        ui.label(format!(
            "{id}\nLocal ToS velocity pacing backoff (rolling request budget reached; not an upstream 429 rate limit)\nClick to inspect details"
        ));
    } else if call["is_local_acp_pacing"].as_bool().unwrap_or(false) {
        ui.label(format!(
            "{id}\nLocal ACP concurrency pacing backoff (all slots busy; not an upstream 429 rate limit)\nClick to inspect details"
        ));
    } else if call["is_colab_disconnect"].as_bool().unwrap_or(false)
        || call["http_status"].as_u64() == Some(502)
    {
        ui.label(format!(
            "{id}\nHTTP 502 · Colab runtime disconnect (not a 429 rate limit)\nClick to inspect details"
        ));
    } else {
        ui.label(format!(
            "{id}\nToken breakdown unknown\nClick to inspect details"
        ));
    }
}

pub(super) struct CallListData<'a> {
    pub(super) calls: &'a [Value],
    pub(super) report_ptr: usize,
    pub(super) stats: &'a ActivityStats,
    pub(super) verifying: bool,
    pub(super) personas: &'a PersonaIndex,
    pub(super) sigils: &'a BTreeMap<String, design::PersonaSigilSpec>,
    pub(super) gaps_only: bool,
}

pub(super) struct CallListState<'a> {
    pub(super) selected_call: &'a mut Option<String>,
    pub(super) call_filter: &'a mut String,
    pub(super) filter_cache: &'a mut CallFilterCache,
}

pub(super) fn call_list(
    ui: &mut Ui,
    data: &CallListData<'_>,
    state: &mut CallListState<'_>,
) -> Option<String> {
    let calls = data.calls;
    let report_ptr = data.report_ptr;
    let stats = data.stats;
    let verifying = data.verifying;
    let personas = data.personas;
    let sigils = data.sigils;
    let gaps_only = data.gaps_only;
    let selected_call = &mut *state.selected_call;
    let call_filter = &mut *state.call_filter;
    let filter_cache = &mut *state.filter_cache;
    let mut open = None;
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let max = stats.max_tokens;
    let base_offset = (stats.call_count as usize).saturating_sub(calls.len());
    let any_chartable = if gaps_only {
        stats.any_chartable_gaps
    } else {
        stats.any_chartable_all
    };
    let base_total = if gaps_only {
        stats.gap_indices.len()
    } else {
        calls.len()
    };

    let list_card = card(ui)
        .corner_radius(8)
        .stroke(Stroke::new(1.0_f32, p.border))
        .inner_margin(egui::Margin::symmetric(12, 10))
        .shadow(p.shadow())
        .show(ui, |ui| {
            ui.set_min_width((ui.available_width() - 2.0_f32).max(0.0_f32));
            let show_filter = base_total > 20 || !call_filter.is_empty();
            if any_chartable || show_filter {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0_f32;
                    if any_chartable {
                        let mut legend: Vec<(&str, Color32)> = vec![
                            ("Fresh in", p.teal),
                            ("Cached in", p.green),
                            ("Output", p.amber),
                        ];
                        if stats.any_reasoning {
                            legend.push(("Thinking", p.purple));
                        }
                        for (label, color) in legend {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 4.0_f32;
                                let (dot_r, _) = ui.allocate_exact_size(
                                    egui::vec2(7.0_f32, 13.0_f32),
                                    egui::Sense::hover(),
                                );
                                ui.painter()
                                    .circle_filled(dot_r.center(), 3.0_f32, p.ink(color));
                                ui.label(
                                    RichText::new(label)
                                        .monospace()
                                        .size(10.5_f32)
                                        .color(p.muted),
                                );
                            });
                        }
                    }
                    if show_filter {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 4.0_f32;
                            if !call_filter.is_empty()
                                && quiet_chip(ui, "×", "Clear call filter")
                            {
                                call_filter.clear();
                            }
                            ui.add(
                                egui::TextEdit::singleline(call_filter)
                                    .id(ui.make_persistent_id("usage-calls-filter"))
                                    .desired_width(180.0_f32)
                                    .hint_text("Filter persona, status, #…"),
                            );
                        });
                    }
                });
                ui.add_space(6.0_f32);
            }

            // Rebuild filtered indices (newest first) ONLY when report, gap mode, or query changes.
            let query_lower = call_filter.trim().to_lowercase();
            let filter_stale = filter_cache.report_ptr != report_ptr
                || filter_cache.call_len != calls.len()
                || filter_cache.gaps_only != gaps_only
                || filter_cache.query_lower != query_lower;
            if filter_stale {
                filter_cache.report_ptr = report_ptr;
                filter_cache.call_len = calls.len();
                filter_cache.gaps_only = gaps_only;
                filter_cache.query_lower = query_lower.clone();
                filter_cache.indices.clear();

                if query_lower.is_empty() {
                    if gaps_only {
                        filter_cache
                            .indices
                            .extend(stats.gap_indices.iter().copied().rev());
                    } else {
                        filter_cache.indices.extend((0..calls.len()).rev());
                    }
                } else {
                    let num_query = query_lower
                        .strip_prefix('#')
                        .unwrap_or(&query_lower)
                        .parse::<usize>()
                        .ok();
                    let matches = |idx: usize| -> bool {
                        let call = &calls[idx];
                        if num_query.is_some_and(|n| n == base_offset + idx + 1) {
                            return true;
                        }
                        let actor = s(call, "actor");
                        let name = persona_name(personas, actor);
                        let id = s(call, "id");
                        let state_raw = s(call, "state");
                        let mode_raw = s(call, "mode");
                        let kind_pill = call_kind_pill_label(call);
                        let mode_label = call_mode_label(call);
                        name.to_lowercase().contains(&query_lower)
                            || actor.to_lowercase().contains(&query_lower)
                            || id.to_lowercase().contains(&query_lower)
                            || state_raw.to_lowercase().contains(&query_lower)
                            || mode_raw.to_lowercase().contains(&query_lower)
                            || kind_pill.to_lowercase().contains(&query_lower)
                            || mode_label.to_lowercase().contains(&query_lower)
                    };
                    if gaps_only {
                        for &idx in stats.gap_indices.iter().rev() {
                            if matches(idx) {
                                filter_cache.indices.push(idx);
                            }
                        }
                    } else {
                        for idx in (0..calls.len()).rev() {
                            if matches(idx) {
                                filter_cache.indices.push(idx);
                            }
                        }
                    }
                }
                filter_cache.heights.clear();
                filter_cache.prefix_y.clear();
                filter_cache.layout_width_bucket = -1;
                filter_cache.prefix_dirty = false;
                filter_cache.prefix_retry_epoch = None;
                filter_cache.prefix_retry_frame = 0;
                filter_cache.prefix_retry_streak = 0;
            }

            let total_matching = filter_cache.indices.len();
            let inner_w = ui.available_width();
            let wide_table = inner_w >= 720.0_f32;
            let col_gap = 8.0_f32;
            let num_w = if stats.call_count >= 1_000 {
                48.0_f32
            } else {
                38.0_f32
            };
            let persona_w = (inner_w * 0.19_f32).clamp(108.0_f32, 160.0_f32);
            let kind_w = 82.0_f32;
            let total_w = 72.0_f32;
            let status_w = 138.0_f32;
            let actions_w = 116.0_f32;
            let bar_w = (inner_w
                - num_w
                - persona_w
                - kind_w
                - total_w
                - status_w
                - actions_w
                - col_gap * 6.0_f32
                - 8.0_f32)
                .max(64.0_f32);

            if wide_table && total_matching > 0 {
                egui::Frame::NONE
                    .inner_margin(egui::Margin::symmetric(4, 2))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = col_gap;
                            table_cell(
                                ui,
                                num_w,
                                16.0_f32,
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.label(design::caption("#", p.muted));
                                },
                            );
                            table_cell(
                                ui,
                                persona_w,
                                16.0_f32,
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.label(design::caption("Persona", p.muted));
                                },
                            );
                            table_cell(
                                ui,
                                kind_w,
                                16.0_f32,
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.label(design::caption("Kind", p.muted));
                                },
                            );
                            table_cell(
                                ui,
                                bar_w,
                                16.0_f32,
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.label(design::caption("Token mix", p.muted));
                                },
                            );
                            table_cell(
                                ui,
                                total_w,
                                16.0_f32,
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(design::caption("Tokens", p.muted));
                                },
                            );
                            table_cell(
                                ui,
                                status_w,
                                16.0_f32,
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.label(design::caption("Status", p.muted));
                                },
                            );
                            table_cell(
                                ui,
                                actions_w,
                                16.0_f32,
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(design::caption("Records", p.muted));
                                },
                            );
                        });
                    });
                ui.add_space(2.0_f32);
                design::divider_h(ui);
                ui.add_space(2.0_f32);
            }

            if total_matching == 0 {
                ui.label(
                    RichText::new("No calls match the current filter.")
                        .size(theme::SMALL_TEXT)
                        .color(p.muted),
                );
                return;
            }

            // Ensure per-row height estimates & prefix sums for O(log N) viewport culling.
            let w_bucket = (inner_w / 16.0_f32).round() as i32;
            let selection_changed = filter_cache.layout_selected != *selected_call;
            if filter_cache.heights.len() != total_matching
                || filter_cache.layout_width_bucket != w_bucket
                || selection_changed
            {
                filter_cache.heights.clear();
                filter_cache.heights.reserve(total_matching);
                for (pos, &call_idx) in filter_cache.indices.iter().enumerate() {
                    let call = &calls[call_idx];
                    let expanded = selected_call.as_deref() == Some(s(call, "id"));
                    filter_cache.heights.push(estimate_receipt_row_height(
                        call,
                        wide_table,
                        expanded,
                        pos > 0,
                    ));
                }
                rebuild_prefix_y(&filter_cache.heights, &mut filter_cache.prefix_y);
                filter_cache.layout_width_bucket = w_bucket;
                filter_cache.layout_selected = selected_call.clone();
                filter_cache.prefix_dirty = false;
                let reset_retry = selection_changed
                    || filter_cache.prefix_retry_epoch.is_some_and(
                        |(anchor_w, plen, _, _)| {
                            plen != total_matching || anchor_w.abs_diff(w_bucket) > 1
                        },
                    );
                if reset_retry {
                    filter_cache.prefix_retry_epoch = None;
                    filter_cache.prefix_retry_frame = 0;
                    filter_cache.prefix_retry_streak = 0;
                }
            } else if filter_cache.prefix_dirty {
                rebuild_prefix_y(&filter_cache.heights, &mut filter_cache.prefix_y);
                filter_cache.prefix_dirty = false;
            }

            let total_h = filter_cache
                .prefix_y
                .get(total_matching)
                .copied()
                .unwrap_or(0.0_f32);
            let (list_rect, _) =
                ui.allocate_exact_size(egui::vec2(inner_w, total_h), egui::Sense::hover());

            let clip = ui.clip_rect();
            let overscan = 160.0_f32;
            let vis_top = (clip.top() - list_rect.top() - overscan).max(0.0_f32);
            let vis_bot = (clip.bottom() - list_rect.top() + overscan).clamp(0.0_f32, total_h);

            if vis_bot > vis_top {
                let vis_start = filter_cache.prefix_y[1..=total_matching]
                    .partition_point(|&bot| bot <= vis_top)
                    .min(total_matching);
                let vis_end = filter_cache.prefix_y[..total_matching]
                    .partition_point(|&top| top < vis_bot)
                    .max(vis_start)
                    .min(total_matching);

                if vis_start < vis_end {
                    let y_min = list_rect.top() + filter_cache.prefix_y[vis_start];
                    let y_max =
                        (list_rect.top() + filter_cache.prefix_y[vis_end]).max(list_rect.bottom());
                    let sub_rect = Rect::from_x_y_ranges(list_rect.x_range(), y_min..=y_max);

                    let mut toggled_id: Option<String> = None;
                    let row_spacing_y = ui.spacing().item_spacing.y;
                    ui.scope_builder(egui::UiBuilder::new().max_rect(sub_rect), |list_ui| {
                        list_ui.spacing_mut().item_spacing.y = 0.0_f32;
                        for pos in vis_start..vis_end {
                            let i = filter_cache.indices[pos];
                            let call = &calls[i];
                            let bar_mix = stats.call_bars.get(i).copied().unwrap_or_default();
                            let before_y = list_ui.cursor().top();

                            if pos > 0 {
                                list_ui.add_space(2.0_f32);
                                design::divider_h(list_ui);
                                list_ui.add_space(2.0_f32);
                            }

                            let id = s(call, "id");
                            let actor = s(call, "actor");
                            let actor_name = persona_name(personas, actor);
                            let call_num = base_offset + i + 1;
                            let (kind_label, kind_tone) = call_kind_badge(call);
                            let (state_label, state_tone) = call_state_badge(call, p);
                            let total_str = call["usage"]["total_tokens"]
                                .as_u64()
                                .map(number)
                                .unwrap_or_else(|| "unknown".into());
                            let total_col = if call["usage"]["total_tokens"].is_u64() {
                                p.text
                            } else {
                                p.muted
                            };
                            let fallback_spec = design::PersonaSigilSpec::seeded(actor);
                            let spec = sigils.get(actor).unwrap_or(&fallback_spec);

                            list_ui.push_id(id, |ui| {
                                ui.spacing_mut().item_spacing.y = row_spacing_y;
                                let expanded = selected_call.as_deref() == Some(id);
                                let mut toggled = false;
                                let mut hovered_now = false;

                                // Zero-lag same-frame hover background via reserved painter slot
                                let bg_slot = ui.painter().add(egui::Shape::Noop);
                                let frame_resp = egui::Frame::new()
                                    .fill(Color32::TRANSPARENT)
                                    .corner_radius(5)
                                    .inner_margin(egui::Margin::symmetric(4, 4))
                                    .show(ui, |ui| {
                                        ui.set_min_width(ui.available_width());
                                        if wide_table {
                                            let row_h = 24.0_f32;
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = col_gap;
                                                let click_group = ui
                                                    .horizontal(|ui| {
                                                        ui.spacing_mut().item_spacing.x = col_gap;
                                                        table_cell(
                                                            ui,
                                                            num_w,
                                                            row_h,
                                                            egui::Layout::left_to_right(
                                                                egui::Align::Center,
                                                            ),
                                                            |ui| {
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        RichText::new(format!(
                                                                            "{} {}",
                                                                            if expanded {
                                                                                "▾"
                                                                            } else {
                                                                                "▸"
                                                                            },
                                                                            call_num
                                                                        ))
                                                                        .monospace()
                                                                        .size(11.0_f32)
                                                                        .color(if expanded {
                                                                            p.accent
                                                                        } else {
                                                                            p.muted
                                                                        }),
                                                                    )
                                                                    .selectable(false),
                                                                );
                                                            },
                                                        );
                                                        table_cell(
                                                            ui,
                                                            persona_w,
                                                            row_h,
                                                            egui::Layout::left_to_right(
                                                                egui::Align::Center,
                                                            ),
                                                            |ui| {
                                                                ui.spacing_mut().item_spacing.x =
                                                                    6.0_f32;
                                                                let (sig_rect, _) = ui
                                                                    .allocate_exact_size(
                                                                        egui::Vec2::splat(20.0_f32),
                                                                        egui::Sense::hover(),
                                                                    );
                                                                design::persona_sigil(
                                                                    ui,
                                                                    sig_rect,
                                                                    actor_name,
                                                                    persona_color(actor),
                                                                    spec,
                                                                );
                                                                let name_rich = if expanded {
                                                                    design::semibold(
                                                                        actor_name,
                                                                        13.0_f32,
                                                                    )
                                                                    .color(p.text)
                                                                } else {
                                                                    RichText::new(actor_name)
                                                                        .size(13.0_f32)
                                                                        .color(p.text)
                                                                };
                                                                ui.add(
                                                                    egui::Label::new(name_rich)
                                                                        .truncate()
                                                                        .selectable(false),
                                                                );
                                                            },
                                                        );
                                                        table_cell(
                                                            ui,
                                                            kind_w,
                                                            row_h,
                                                            egui::Layout::left_to_right(
                                                                egui::Align::Center,
                                                            ),
                                                            |ui| {
                                                                design::pill_tag(
                                                                    ui,
                                                                    kind_label,
                                                                    kind_tone,
                                                                    false,
                                                                    true,
                                                                );
                                                            },
                                                        );
                                                        table_cell(
                                                            ui,
                                                            bar_w,
                                                            row_h,
                                                            egui::Layout::left_to_right(
                                                                egui::Align::Center,
                                                            ),
                                                            |ui| {
                                                                paint_token_bar_aligned(
                                                                    ui, bar_mix, max, bar_w,
                                                                );
                                                            },
                                                        );
                                                        table_cell(
                                                            ui,
                                                            total_w,
                                                            row_h,
                                                            egui::Layout::right_to_left(
                                                                egui::Align::Center,
                                                            ),
                                                            |ui| {
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        RichText::new(&total_str)
                                                                            .monospace()
                                                                            .size(11.5_f32)
                                                                            .color(total_col),
                                                                    )
                                                                    .selectable(false),
                                                                );
                                                            },
                                                        );
                                                        table_cell(
                                                            ui,
                                                            status_w,
                                                            row_h,
                                                            egui::Layout::left_to_right(
                                                                egui::Align::Center,
                                                            ),
                                                            |ui| {
                                                                design::pill_tag(
                                                                    ui,
                                                                    &state_label,
                                                                    state_tone,
                                                                    false,
                                                                    true,
                                                                );
                                                            },
                                                        );
                                                    })
                                                    .response;
                                                let interact = ui
                                                    .interact(
                                                        click_group.rect,
                                                        ui.id().with("call-row-click"),
                                                        egui::Sense::click(),
                                                    )
                                                    .on_hover_cursor(
                                                        egui::CursorIcon::PointingHand,
                                                    )
                                                    .on_hover_ui(|ui| {
                                                        paint_call_row_tooltip(
                                                            ui,
                                                            id,
                                                            call,
                                                            bar_mix.chartable,
                                                        );
                                                    });
                                                hovered_now =
                                                    interact.hovered() || interact.has_focus();
                                                if interact.clicked() {
                                                    toggled = true;
                                                }

                                                table_cell(
                                                    ui,
                                                    actions_w,
                                                    row_h,
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        ui.spacing_mut().item_spacing.x = 4.0_f32;
                                                        if let Some(receipt) =
                                                            call["receipt"].as_str()
                                                        {
                                                            if quiet_chip_resp(ui, "Receipt")
                                                                .on_hover_ui(|ui| {
                                                                    ui.label(format!(
                                                                        "Open provider receipt\n{receipt}"
                                                                    ));
                                                                })
                                                                .clicked()
                                                            {
                                                                open = Some(receipt.into());
                                                            }
                                                        }
                                                        if call["mode"].is_string() {
                                                            let snap = s(call, "snapshot");
                                                            if quiet_chip_resp(ui, "Input")
                                                                .on_hover_ui(|ui| {
                                                                    ui.label(format!(
                                                                        "Open local input\n{snap}"
                                                                    ));
                                                                })
                                                                .clicked()
                                                            {
                                                                open = Some(snap.into());
                                                            }
                                                        }
                                                    },
                                                );
                                            });
                                        } else {
                                            let head_resp = ui
                                                .horizontal(|ui| {
                                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(format!(
                                                                "{} #{}",
                                                                if expanded { "▾" } else { "▸" },
                                                                call_num
                                                            ))
                                                            .monospace()
                                                            .size(11.0_f32)
                                                            .color(if expanded {
                                                                p.accent
                                                            } else {
                                                                p.muted
                                                            }),
                                                        )
                                                        .selectable(false),
                                                    );
                                                    let (sig_rect, _) = ui.allocate_exact_size(
                                                        egui::Vec2::splat(20.0_f32),
                                                        egui::Sense::hover(),
                                                    );
                                                    design::persona_sigil(
                                                        ui,
                                                        sig_rect,
                                                        actor_name,
                                                        persona_color(actor),
                                                        spec,
                                                    );
                                                    ui.add(
                                                        egui::Label::new(
                                                            design::semibold(actor_name, 13.0_f32)
                                                                .color(p.text),
                                                        )
                                                        .truncate()
                                                        .selectable(false),
                                                    );
                                                    design::pill_tag(
                                                        ui,
                                                        kind_label,
                                                        kind_tone,
                                                        false,
                                                        true,
                                                    );
                                                    design::pill_tag(
                                                        ui,
                                                        &state_label,
                                                        state_tone,
                                                        false,
                                                        true,
                                                    );
                                                    ui.with_layout(
                                                        egui::Layout::right_to_left(
                                                            egui::Align::Center,
                                                        ),
                                                        |ui| {
                                                            ui.add(
                                                                egui::Label::new(
                                                                    RichText::new(&total_str)
                                                                        .monospace()
                                                                        .size(11.5_f32)
                                                                        .color(total_col),
                                                                )
                                                                .selectable(false),
                                                            );
                                                        },
                                                    );
                                                })
                                                .response;
                                            let interact = ui
                                                .interact(
                                                    head_resp.rect,
                                                    ui.id().with("call-row-click-narrow"),
                                                    egui::Sense::click(),
                                                )
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .on_hover_ui(|ui| {
                                                    paint_call_row_tooltip(
                                                        ui,
                                                        id,
                                                        call,
                                                        bar_mix.chartable,
                                                    );
                                                });
                                            hovered_now =
                                                interact.hovered() || interact.has_focus();
                                            if interact.clicked() {
                                                toggled = true;
                                            }
                                            ui.add_space(4.0_f32);
                                            ui.horizontal(|ui| {
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(
                                                        egui::Align::Center,
                                                    ),
                                                    |ui| {
                                                        ui.spacing_mut().item_spacing.x = 4.0_f32;
                                                        if let Some(receipt) =
                                                            call["receipt"].as_str()
                                                        {
                                                            if quiet_chip_resp(ui, "Receipt")
                                                                .on_hover_ui(|ui| {
                                                                    ui.label(format!(
                                                                        "Open provider receipt\n{receipt}"
                                                                    ));
                                                                })
                                                                .clicked()
                                                            {
                                                                open = Some(receipt.into());
                                                            }
                                                        }
                                                        if call["mode"].is_string() {
                                                            let snap = s(call, "snapshot");
                                                            if quiet_chip_resp(ui, "Input")
                                                                .on_hover_ui(|ui| {
                                                                    ui.label(format!(
                                                                        "Open local input\n{snap}"
                                                                    ));
                                                                })
                                                                .clicked()
                                                            {
                                                                open = Some(snap.into());
                                                            }
                                                        }
                                                        let narrow_bar_w = (ui.available_width()
                                                            - 6.0_f32)
                                                            .max(64.0_f32);
                                                        ui.with_layout(
                                                            egui::Layout::left_to_right(
                                                                egui::Align::Center,
                                                            ),
                                                            |ui| {
                                                                if token_bar(
                                                                    ui,
                                                                    bar_mix,
                                                                    max,
                                                                    narrow_bar_w,
                                                                    id,
                                                                    call,
                                                                ) {
                                                                    toggled = true;
                                                                }
                                                            },
                                                        );
                                                    },
                                                );
                                            });
                                        }
                                    })
                                    .response;

                                let row_fill = if expanded {
                                    Some(
                                        p.selection
                                            .gamma_multiply(if dark { 0.50_f32 } else { 0.40_f32 }),
                                    )
                                } else if hovered_now {
                                    Some(p.hover.gamma_multiply(0.70_f32))
                                } else {
                                    None
                                };
                                if let Some(fill) = row_fill {
                                    ui.painter().set(
                                        bg_slot,
                                        egui::epaint::RectShape::filled(
                                            frame_resp.rect,
                                            CornerRadius::same(5),
                                            fill,
                                        ),
                                    );
                                }

                                if toggled {
                                    toggled_id = Some(id.to_owned());
                                }

                                if expanded {
                                    paint_expanded_call_detail(ui, call, p);
                                }

                                let evidence = s(call, "input_evidence");
                                if evidence != "verified_completed_input"
                                    && evidence != "pending_verification"
                                {
                                    ui.add_space(3.0_f32);
                                    ui.horizontal_wrapped(|ui| {
                                        design::pill_tag(
                                            ui,
                                            &title(evidence),
                                            theme::ACCENT,
                                            false,
                                            true,
                                        );
                                    });
                                }
                                for key in ["receipt_problem", "input_problem"] {
                                    if let Some(reason) = call[key].as_str() {
                                        ui.add_space(4.0_f32);
                                        let wash = p.wash(theme::ACCENT);
                                        let ink = p.ink_on(theme::ACCENT, wash);
                                        let well = egui::Frame::new()
                                            .fill(wash)
                                            .stroke(Stroke::NONE)
                                            .corner_radius(6)
                                            .inner_margin(egui::Margin::symmetric(12, 7))
                                            .show(ui, |ui| {
                                                ui.set_min_width(ui.available_width());
                                                ui.horizontal_top(|ui| {
                                                    theme::glyph(ui, Icon::Alert, ink);
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(reason)
                                                                .size(theme::SMALL_TEXT)
                                                                .color(ink),
                                                        )
                                                        .wrap(),
                                                    );
                                                });
                                            });
                                        let wr = well.response.rect;
                                        ui.painter().rect_filled(
                                            egui::Rect::from_min_max(
                                                egui::pos2(wr.left() + 1.0_f32, wr.top() + 5.0_f32),
                                                egui::pos2(
                                                    wr.left() + 3.5_f32,
                                                    wr.bottom() - 5.0_f32,
                                                ),
                                            ),
                                            CornerRadius::same(2),
                                            ink,
                                        );
                                    }
                                }
                            });

                            let actual_h = (list_ui.cursor().top() - before_y).max(24.0_f32);
                            if (actual_h - filter_cache.heights[pos]).abs() > 0.5_f32 {
                                filter_cache.heights[pos] = actual_h;
                                filter_cache.prefix_dirty = true;
                            }
                        }
                    });

                    if let Some(tid) = toggled_id {
                        if selected_call.as_deref() == Some(tid.as_str()) {
                            *selected_call = None;
                        } else {
                            *selected_call = Some(tid);
                        }
                        filter_cache.prefix_dirty = true;
                        filter_cache.prefix_retry_epoch = None;
                        filter_cache.prefix_retry_frame = 0;
                        filter_cache.prefix_retry_streak = 0;
                    }
                    if filter_cache.prefix_dirty {
                        let frame = ui.ctx().cumulative_frame_nr();
                        let anchored_epoch = filter_cache.prefix_retry_epoch.filter(
                            |&(anchor_w, plen, pvs, pve)| {
                                plen == total_matching
                                    && pvs == vis_start
                                    && pve == vis_end
                                    && anchor_w.abs_diff(w_bucket) <= 1
                            },
                        );
                        let (next_epoch, streak) = match anchored_epoch {
                            // Allow up to a 2-frame gap so a rebuild frame that toggles the
                            // scrollbar on the following frame still counts as the same oscillation.
                            Some(anchor_epoch)
                                if filter_cache.prefix_retry_streak > 0
                                    && frame
                                        <= filter_cache.prefix_retry_frame.saturating_add(2) =>
                            {
                                (
                                    anchor_epoch,
                                    filter_cache.prefix_retry_streak.saturating_add(1),
                                )
                            }
                            Some(anchor_epoch)
                                if filter_cache.prefix_retry_streak > MAX_PREFIX_DIRTY_REPAINTS =>
                            {
                                (anchor_epoch, filter_cache.prefix_retry_streak)
                            }
                            _ => ((w_bucket, total_matching, vis_start, vis_end), 1),
                        };
                        filter_cache.prefix_retry_epoch = Some(next_epoch);
                        filter_cache.prefix_retry_frame = frame;
                        filter_cache.prefix_retry_streak =
                            streak.min(MAX_PREFIX_DIRTY_REPAINTS.saturating_add(1));
                        if streak <= MAX_PREFIX_DIRTY_REPAINTS {
                            ui.ctx().request_repaint();
                        } else {
                            rebuild_prefix_y(&filter_cache.heights, &mut filter_cache.prefix_y);
                            filter_cache.prefix_dirty = false;
                        }
                    }
                }
            }

            let partial_window = verifying && base_offset > 0;
            if partial_window {
                ui.add_space(6.0_f32);
                design::divider_h(ui);
                ui.add_space(5.0_f32);
                ui.label(
                    RichText::new(format!(
                        "Showing newest {} loaded ({} total · loading full history…)",
                        number(total_matching as u64),
                        counted(stats.call_count, "call", "calls"),
                    ))
                    .size(11.5_f32)
                    .color(p.muted),
                );
            }
        });
    design::specimen_card_chrome(ui.painter(), list_card.response.rect, 8.0_f32, None, p, dark);
    open
}

fn paint_expanded_call_detail(ui: &mut Ui, call: &Value, p: theme::Palette) {
    ui.add_space(4.0_f32);
    egui::Frame::new()
        .fill(p.plinth)
        .stroke(Stroke::new(0.8_f32, p.border))
        .corner_radius(6)
        .inner_margin(egui::Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                let (kind_label, kind_tone) = call_kind_badge(call);
                design::pill_tag(ui, kind_label, kind_tone, false, true);
                ui.label(
                    RichText::new(format!(
                        "{}  ·  {}  ·  {}",
                        call_mode_label(call),
                        time_label(call["created"].as_i64().unwrap_or_default()),
                        connection(call)
                    ))
                    .size(11.5_f32)
                    .color(p.muted),
                );
            });
            if call["receipt_problem"].is_string() {
                ui.add_space(2.0_f32);
                ui.label(
                    RichText::new("No provider measurements attributed to this call.")
                        .size(12.0_f32)
                        .color(p.muted),
                );
            } else {
                ui.add_space(3.0_f32);
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "Provider report: {}",
                            call["reported_model"]
                                .as_str()
                                .unwrap_or("model unknown")
                        ))
                        .size(12.0_f32)
                        .color(p.muted),
                    );
                    design::pill_tag(
                        ui,
                        call["reported_effort"]
                            .as_str()
                            .unwrap_or("effort unknown"),
                        p.muted,
                        true,
                        false,
                    );
                });

                let fmt_opt_bytes = |v: &Value| -> String {
                    v.as_u64()
                        .map(|b| format!("{} ({} B)", human_bytes(b), number(b)))
                        .unwrap_or_else(|| "unknown".to_owned())
                };
                let prompt_s = fmt_opt_bytes(&call["prompt_bytes"]);
                let req_s = fmt_opt_bytes(&call["request_bytes"]);
                let schema_s = fmt_opt_bytes(&call["schema_bytes"]);

                let reasoning = reasoning_note(&call["usage"]["reasoning_tokens"])
                    .map(|n| format!(" ({n})"))
                    .unwrap_or_default();
                let ttl_write_sum = call["usage"]["cache_write_30m_input_tokens"]
                    .as_u64()
                    .unwrap_or(0)
                    .saturating_add(
                        call["usage"]["cache_write_12h_input_tokens"]
                            .as_u64()
                            .unwrap_or(0),
                    );
                let cache_write_part = call["usage"]["cache_write_input_tokens"]
                    .as_u64()
                    .map(|w| w.max(ttl_write_sum))
                    .or_else(|| (ttl_write_sum > 0).then_some(ttl_write_sum))
                    .map(|w| format!("  ·  {} cache write", number(w)))
                    .unwrap_or_default();

                let elapsed_s = call["elapsed_ms"]
                    .as_u64()
                    .map(format_ms)
                    .unwrap_or_else(|| "unknown".to_owned());
                let cost_s = call["usage"]["actual_cost_microusd"]
                    .as_u64()
                    .map(|micro| {
                        let usd = micro as f64 / 1_000_000.0_f64;
                        format!("${usd:.6} USD")
                    })
                    .unwrap_or_else(|| "unknown".to_owned());

                ui.add_space(4.0_f32);
                ui.label(
                    RichText::new(format!(
                        "Raw bytes:  Prompt {prompt_s}  ·  Request {req_s}  ·  Schema {schema_s}"
                    ))
                    .monospace()
                    .size(11.5_f32)
                    .color(p.text),
                );
                ui.label(
                    RichText::new(format!(
                        "Tokens:     Total {}  ·  Input {}  ·  Cached {}{cache_write_part}  ·  Output {}{reasoning}",
                        value(&call["usage"]["total_tokens"]),
                        value(&call["usage"]["input_tokens"]),
                        value(&call["usage"]["cached_input_tokens"]),
                        value(&call["usage"]["output_tokens"]),
                    ))
                    .monospace()
                    .size(11.5_f32)
                    .color(p.text),
                );
                ui.label(
                    RichText::new(format!(
                        "Wall-clock: {elapsed_s}  ·  Billed USD: {cost_s}"
                    ))
                    .monospace()
                    .size(11.5_f32)
                    .color(p.text),
                );

                let call_images = call["images"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                if !call_images.is_empty() {
                    ui.add_space(4.0_f32);
                    for img in call_images {
                        let reference = s(img, "reference");
                        let mime = img["mime"].as_str().unwrap_or("image");
                        let size_s = img["bytes"]
                            .as_u64()
                            .map(|b| format!("{} ({} B)", human_bytes(b), number(b)))
                            .unwrap_or_else(|| "unknown".to_owned());
                        ui.horizontal_wrapped(|ui| {
                            design::pill_tag(ui, mime, PURPLE, true, false);
                            ui.label(
                                RichText::new(format!("{}  ·  {size_s}", excerpt(reference, 42)))
                                    .monospace()
                                    .size(11.0_f32)
                                    .color(p.muted),
                            )
                            .on_hover_text(reference);
                        });
                    }
                }

                let call_sources = call["sources"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                if !call_sources.is_empty() {
                    ui.add_space(5.0_f32);
                    design::divider_h(ui);
                    ui.add_space(4.0_f32);
                    for source in call_sources {
                        let reference = s(source, "reference");
                        let range = if let Some(range) = source["range"].as_array() {
                            format!("  ·  bytes {}–{}", range[0], range[1])
                        } else {
                            String::new()
                        };
                        ui.horizontal_wrapped(|ui| {
                            design::pill_tag(ui, s(source, "via"), theme::BLUE, true, false);
                            ui.label(
                                RichText::new(format!("{}{range}", excerpt(reference, 42)))
                                    .size(11.5_f32)
                                    .color(p.muted),
                            )
                            .on_hover_text(reference);
                        });
                    }
                }
            }
        });
}

fn paint_token_bar_aligned(
    ui: &mut Ui,
    mix: CallBarMix,
    max: u64,
    width: f32,
) -> egui::Response {
    let p = theme::palette(ui);
    let bar_w = width.max(24.0_f32);
    let (bounds, response) =
        ui.allocate_exact_size(egui::vec2(bar_w, 16.0_f32), egui::Sense::hover());
    let track = egui::Rect::from_center_size(bounds.center(), egui::vec2(bar_w, 9.0_f32));
    let radius = 4_u8;
    let painter = ui.painter();
    painter.rect_filled(track, radius, p.field);
    if mix.chartable && max > 0 {
        let segments: Vec<(u64, Color32)> = [
            (mix.fresh, p.teal),
            (mix.cached, p.green),
            (mix.direct_output, p.amber),
            (mix.reasoning, p.purple),
        ]
        .into_iter()
        .filter(|&(tokens, _)| tokens > 0)
        .collect();
        if !segments.is_empty() {
            let clip = painter.clip_rect().intersect(track);
            if clip.width() > 0.0_f32 && clip.height() > 0.0_f32 {
                let clipped = painter.with_clip_rect(clip);
                let mut x = track.left();
                let last_idx = segments.len() - 1;
                for (idx, &(tokens, color)) in segments.iter().enumerate() {
                    let seg_w = (bar_w * (tokens as f64 / max as f64) as f32).max(1.5_f32);
                    let right = (x + seg_w).min(track.right());
                    if right > x {
                        let lr = if idx == 0 { radius } else { 0_u8 };
                        let rr = if idx == last_idx { radius } else { 0_u8 };
                        clipped.rect_filled(
                            egui::Rect::from_min_max(
                                egui::pos2(x, track.top()),
                                egui::pos2(right, track.bottom()),
                            ),
                            CornerRadius {
                                nw: lr,
                                sw: lr,
                                ne: rr,
                                se: rr,
                            },
                            p.ink(color).gamma_multiply(0.88_f32),
                        );
                    }
                    x = right;
                    if x >= track.right() {
                        break;
                    }
                }
            }
        }
    }
    painter.rect_stroke(
        track,
        radius,
        Stroke::new(0.6_f32, p.border.gamma_multiply(0.65_f32)),
        egui::StrokeKind::Inside,
    );
    response
}

fn token_bar(
    ui: &mut Ui,
    mix: CallBarMix,
    max: u64,
    width: f32,
    id: &str,
    call: &Value,
) -> bool {
    let resp = paint_token_bar_aligned(ui, mix, max, width);
    ui.interact(
        resp.rect,
        ui.id().with("token-bar-click"),
        egui::Sense::click(),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
    .on_hover_ui(|ui| paint_call_row_tooltip(ui, id, call, mix.chartable))
    .clicked()
}
