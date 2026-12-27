//! Tab 5: Calls & Quotas Ledger (exact UTC timestamps, account, persona & purpose).

use super::{
    compact_tokens,
    fmt::{
        badge, billing_color, fmt_call_raw_bytes, fmt_market_equiv_usd, fmt_tok_s,
        format_colab_accelerator_headline, format_colab_compact_badge, format_colab_memory_spec,
        is_colab_disconnect_call, is_true_rate_limit_or_quota, paint_inline_persona_sigil,
        persona_key,
    },
    fmt_duration_ms, fmt_int, fmt_usd,
};
use super::super::{
    hardware::{remote_hardware_tier_badge, RemoteAcceleratorKind},
    pricing::BillingMode,
    store::{fmt_utc_datetime_sec, CostObservation, EnrichedCall, TrackerRollup},
    CallFilter, TrackerController,
};
use crate::desktop::{design, theme};
use eframe::egui::{self, vec2, Align, CornerRadius, Layout, Rect, RichText, Stroke, Ui};
use std::borrow::Cow;

const MAX_PREFIX_DIRTY_REPAINTS: u8 = 2;

#[derive(Clone, Copy, Default)]
struct PrefixDirtyRetryState {
    /// `(anchor_w_bucket, total, vis_start, vis_end)` epoch for bounding consecutive
    /// `prefix_dirty` repaints without latching scroll convergence or slow resize drags.
    epoch: Option<(i32, usize, usize, usize)>,
    last_frame: u64,
    streak: u8,
}

fn estimate_call_row_height(item: &EnrichedCall, avail_w: f32) -> f32 {
    let c = &item.raw;
    let header_h = if avail_w < 640.0 { 42.0_f32 } else { 22.0_f32 };
    let purpose_h = 16.0_f32;
    let tokens_h = if c.tokens_reported || c.is_uncertain {
        16.0_f32
    } else {
        0.0_f32
    };
    let bytes_h = if c.prompt_bytes > 0
        || c.request_bytes > 0
        || c.schema_bytes > 0
        || c.stream_bytes > 0
    {
        15.0_f32
    } else {
        0.0_f32
    };
    let abandoned_h = if !c.is_uncertain
        && (c.is_abandoned || c.state == "abandoned_preparation")
        && !c.tokens_reported
        && c.error_message.is_none()
    {
        16.0_f32
    } else {
        0.0_f32
    };
    let err_h = if let Some(err) = &c.error_message {
        let chars_per_line = ((avail_w - 28.0).max(120.0) / 6.8_f32).max(18.0_f32);
        let lines = ((err.len() as f32 + 12.0) / chars_per_line).ceil().clamp(1.0, 8.0);
        lines * 15.0_f32 + 4.0_f32
    } else {
        0.0_f32
    };
    let rl_h = if c.rate_limit.is_some() { 16.0_f32 } else { 0.0_f32 };
    // Frame vertical margin (12px) + inter-line spacing (~8px) + card gap (4px)
    24.0_f32 + header_h + purpose_h + tokens_h + bytes_h + abandoned_h + err_h + rl_h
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

pub(super) fn show_calls_tab(
    ui: &mut Ui,
    ctrl: &mut TrackerController,
    r: &TrackerRollup,
    p: theme::Palette,
) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
        let filter_tabs = [
            (CallFilter::All, "All", Some(r.recent_calls.len())),
            (CallFilter::QuotaAnd429, "429 & Quotas", None),
            (CallFilter::Failed, "Failed", None),
            (CallFilter::Rejected, "Rejected", None),
            (CallFilter::Cached, "Cache Hits", None),
        ];
        design::segmented_tabs(
            ui,
            "llm-tracker-call-filters",
            &mut ctrl.call_filter,
            &filter_tabs,
            Some(p.teal),
        );
        let search_w = ui.available_width().clamp(200.0, 360.0);
        ui.allocate_ui_with_layout(
            vec2(search_w, ui.spacing().interact_size.y),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.set_width(search_w);
                design::search_field(
                    ui,
                    &mut ctrl.call_search,
                    "Search persona, model, error…",
                    "llm-tracker-calls-search",
                );
            },
        );
    });
    ui.add_space(8.0);

    // Memoized CallFilterCache: only rescan `recent_calls` when rollup, filter, or query changes!
    let retry_state_id = ui.id().with("llm-tracker-calls-prefix-retry");
    let q = ctrl.call_search.trim().to_ascii_lowercase();
    if ctrl.call_filter_cache.rollup_seq != ctrl.rollup_seq
        || ctrl.call_filter_cache.filter != ctrl.call_filter
        || ctrl.call_filter_cache.query_lower != q
    {
        ctrl.call_filter_cache.indices.clear();
        for (idx, c) in r.recent_calls.iter().enumerate() {
            let matches_filter = match ctrl.call_filter {
                CallFilter::All => true,
                CallFilter::QuotaAnd429 => is_true_rate_limit_or_quota(&c.raw),
                CallFilter::Failed => {
                    (c.raw.state == "provider_failed" || c.raw.state == "failed")
                        && !c.raw.is_local_acp_pacing
                }
                CallFilter::Rejected => matches!(
                    c.raw.state.as_str(),
                    "rejected" | "probe_invalid" | "unverified_response"
                ),
                CallFilter::Cached => c.raw.cached_input_tokens > 0,
            };
            if !matches_filter {
                continue;
            }
            if !q.is_empty() {
                let hit = c.account_display.to_ascii_lowercase().contains(&q)
                    || c.raw.actor_label.to_ascii_lowercase().contains(&q)
                    || c.raw.model.to_ascii_lowercase().contains(&q)
                    || c.raw.work_title.to_ascii_lowercase().contains(&q)
                    || c.raw.workspace_name.to_ascii_lowercase().contains(&q)
                    || c.raw.invocation_id.to_ascii_lowercase().contains(&q)
                    || c.raw.colab_runtime.as_ref().is_some_and(|rt| {
                        rt.accelerator.to_ascii_lowercase().contains(&q)
                            || rt.variant.to_ascii_lowercase().contains(&q)
                            || rt
                                .gpu_name
                                .as_deref()
                                .is_some_and(|g| g.to_ascii_lowercase().contains(&q))
                            || rt
                                .engine
                                .as_deref()
                                .is_some_and(|e| e.to_ascii_lowercase().contains(&q))
                            || rt
                                .session_name
                                .as_deref()
                                .is_some_and(|s| s.to_ascii_lowercase().contains(&q))
                    })
                    || c.raw
                        .error_message
                        .as_deref()
                        .is_some_and(|e| e.to_ascii_lowercase().contains(&q));
                if !hit {
                    continue;
                }
            }
            ctrl.call_filter_cache.indices.push(idx);
        }
        ctrl.call_filter_cache.rollup_seq = ctrl.rollup_seq;
        ctrl.call_filter_cache.filter = ctrl.call_filter;
        ctrl.call_filter_cache.query_lower = q;
        ctrl.call_filter_cache.heights.clear();
        ctrl.call_filter_cache.prefix_y.clear();
        ctrl.call_filter_cache.width_bucket = -1;
        ctrl.call_filter_cache.prefix_dirty = false;
        ui.ctx()
            .data_mut(|d| d.insert_temp(retry_state_id, PrefixDirtyRetryState::default()));
    }

    let match_count = ctrl.call_filter_cache.indices.len();
    ui.label(
        RichText::new(format!(
            "Showing {} matching {} (newest first · UTC timestamps)",
            fmt_int(match_count as u64),
            if match_count == 1 {
                "invocation"
            } else {
                "invocations"
            }
        ))
        .size(11.0)
        .color(p.muted),
    );
    ui.add_space(4.0);

    if match_count == 0 {
        design::state_card(
            ui,
            design::StateKind::Empty,
            "No matching invocations",
            "Try clearing the search query or switching to All calls.",
            |_| {},
        );
        return;
    }

    let cache = &mut ctrl.call_filter_cache;
    egui::ScrollArea::vertical()
        .id_salt("llm-tracker-calls-scroll")
        .auto_shrink([false, false])
        .show_viewport(ui, |ui, viewport| {
            let avail_w = ui.available_width().max(160.0_f32);
            let w_bucket = (avail_w / 16.0_f32).round() as i32;
            let total = cache.indices.len();
            if cache.heights.len() != total || cache.width_bucket != w_bucket {
                cache.heights.clear();
                cache.heights.reserve(total);
                for &idx in &cache.indices {
                    let h = r
                        .recent_calls
                        .get(idx)
                        .map(|item| estimate_call_row_height(item, avail_w))
                        .unwrap_or(72.0_f32);
                    cache.heights.push(h);
                }
                rebuild_prefix_y(&cache.heights, &mut cache.prefix_y);
                cache.width_bucket = w_bucket;
                cache.prefix_dirty = false;
                let reset_retry = ui
                    .ctx()
                    .data(|d| d.get_temp::<PrefixDirtyRetryState>(retry_state_id))
                    .and_then(|s| s.epoch)
                    .is_some_and(|(anchor_w, plen, _, _)| {
                        plen != total || anchor_w.abs_diff(w_bucket) > 1
                    });
                if reset_retry {
                    ui.ctx().data_mut(|d| {
                        d.insert_temp(retry_state_id, PrefixDirtyRetryState::default());
                    });
                }
            } else if cache.prefix_dirty {
                rebuild_prefix_y(&cache.heights, &mut cache.prefix_y);
                cache.prefix_dirty = false;
            }

            let total_h = cache.prefix_y.get(total).copied().unwrap_or(0.0_f32) + 12.0_f32;
            ui.set_height(total_h);

            let overscan = 180.0_f32;
            let vis_top = (viewport.min.y - overscan).max(0.0_f32);
            let vis_bot = (viewport.max.y + overscan).min(total_h);
            let vis_start = cache.prefix_y[1..=total]
                .partition_point(|&bot| bot <= vis_top)
                .min(total);
            let vis_end = cache.prefix_y[..total]
                .partition_point(|&top| top < vis_bot)
                .max(vis_start)
                .min(total);
            if vis_start >= vis_end {
                return;
            }

            let content_top = ui.max_rect().top();
            let y_min = content_top + cache.prefix_y[vis_start];
            let y_max = (content_top + cache.prefix_y[vis_end]).max(content_top + viewport.max.y);
            let sub_rect = Rect::from_x_y_ranges(ui.max_rect().x_range(), y_min..=y_max);

            ui.scope_builder(egui::UiBuilder::new().max_rect(sub_rect), |viewport_ui| {
                viewport_ui.spacing_mut().item_spacing.y = 0.0_f32;
                for pos in vis_start..vis_end {
                    let idx = cache.indices[pos];
                    let Some(item) = r.recent_calls.get(idx) else {
                        continue;
                    };
                    let before_y = viewport_ui.cursor().top();
                    viewport_ui.push_id(("call-row", idx), |ui| {
                        ui.spacing_mut().item_spacing.y = 2.0_f32;
                        paint_call_card(ui, item, p);
                    });
                    viewport_ui.add_space(4.0);
                    let actual_h = (viewport_ui.cursor().top() - before_y).max(24.0_f32);
                    if (actual_h - cache.heights[pos]).abs() > 0.5_f32 {
                        cache.heights[pos] = actual_h;
                        cache.prefix_dirty = true;
                    }
                }
            });

            if cache.prefix_dirty {
                let frame = ui.ctx().cumulative_frame_nr();
                let prev = ui
                    .ctx()
                    .data(|d| d.get_temp::<PrefixDirtyRetryState>(retry_state_id))
                    .unwrap_or_default();
                let anchored_epoch = prev.epoch.filter(|&(anchor_w, plen, pvs, pve)| {
                    plen == total
                        && pvs == vis_start
                        && pve == vis_end
                        && anchor_w.abs_diff(w_bucket) <= 1
                });
                let (next_epoch, streak) = match anchored_epoch {
                    // Allow up to a 2-frame gap so a rebuild frame that toggles the
                    // scrollbar on the following frame still counts as the same oscillation.
                    Some(anchor_epoch)
                        if prev.streak > 0 && frame <= prev.last_frame.saturating_add(2) =>
                    {
                        (anchor_epoch, prev.streak.saturating_add(1))
                    }
                    Some(anchor_epoch) if prev.streak > MAX_PREFIX_DIRTY_REPAINTS => {
                        (anchor_epoch, prev.streak)
                    }
                    _ => ((w_bucket, total, vis_start, vis_end), 1),
                };
                ui.ctx().data_mut(|d| {
                    d.insert_temp(
                        retry_state_id,
                        PrefixDirtyRetryState {
                            epoch: Some(next_epoch),
                            last_frame: frame,
                            streak: streak.min(MAX_PREFIX_DIRTY_REPAINTS.saturating_add(1)),
                        },
                    );
                });
                if streak <= MAX_PREFIX_DIRTY_REPAINTS {
                    ui.ctx().request_repaint();
                } else {
                    rebuild_prefix_y(&cache.heights, &mut cache.prefix_y);
                    cache.prefix_dirty = false;
                }
            }
        });
}

fn fmt_nonzero_cache_usd(usd: f64) -> String {
    let abs = usd.abs();
    if abs < 0.0001 {
        if usd < 0.0 {
            "-<$0.0001".to_owned()
        } else {
            "<$0.0001".to_owned()
        }
    } else {
        fmt_usd(usd)
    }
}

fn fmt_est_cache_value_usd(usd: f64) -> String {
    let abs = usd.abs();
    if abs <= 1e-9 {
        "$0".to_owned()
    } else if abs < 0.0001 {
        if usd < 0.0 {
            "-<$0.0001".to_owned()
        } else {
            "<$0.0001".to_owned()
        }
    } else if usd < 0.0 {
        format!("-~{}", fmt_usd(abs))
    } else {
        format!("~{}", fmt_usd(abs))
    }
}

fn paint_call_card(ui: &mut Ui, item: &EnrichedCall, p: theme::Palette) {
    let c = &item.raw;
    let is_abandoned_prep = c.state == "abandoned_preparation";
    let is_uncertain = c.is_uncertain || c.state == "uncertain";
    let is_abandoned = !is_uncertain && (c.is_abandoned || is_abandoned_prep);
    let is_colab_dc = is_colab_disconnect_call(c);
    let is_quota_or_429 = is_true_rate_limit_or_quota(c);
    let abandoned_tone = p.amber.lerp_to_gamma(p.muted, 0.25);
    let uncertain_tone = p.coral.lerp_to_gamma(p.amber, 0.35);

    let (st_label, st_tone): (Cow<'static, str>, egui::Color32) = if is_uncertain {
        (Cow::Borrowed("UNCERTAIN (Lane C)"), uncertain_tone)
    } else if is_abandoned_prep {
        (Cow::Borrowed("ABANDONED"), abandoned_tone)
    } else if c.is_local_acp_velocity_pacing {
        (Cow::Borrowed("TOS PACING"), p.muted)
    } else if c.is_local_acp_pacing {
        (Cow::Borrowed("ACP PACING"), p.muted)
    } else if c.is_daily_free_limit {
        (Cow::Borrowed("429 DAILY LIMIT"), p.coral)
    } else if c.is_quota_error {
        (Cow::Borrowed("QUOTA HIT"), p.coral)
    } else if is_colab_dc {
        if let Some(code) = c.http_status {
            (Cow::Owned(format!("{code} DISCONNECT")), p.amber)
        } else {
            (Cow::Borrowed("COLAB DISCONNECT"), p.amber)
        }
    } else if is_quota_or_429 {
        if c.http_status == Some(429) {
            (Cow::Borrowed("429 RATE LIMIT"), p.amber)
        } else {
            (Cow::Borrowed("RATE LIMIT"), p.amber)
        }
    } else if c.state == "provider_failed" || c.state == "failed" {
        (Cow::Borrowed("PROVIDER FAIL"), p.coral)
    } else if c.state == "rejected" || c.state == "probe_invalid" {
        (Cow::Borrowed("REJECTED"), p.amber)
    } else if c.state == "probe_complete" {
        (Cow::Borrowed("BLIND TWIN"), p.blue)
    } else if c.state == "accepted" || c.state == "completed" {
        (Cow::Borrowed("ACCEPTED"), p.green)
    } else if matches!(c.state.as_str(), "probe_canceled" | "canceled_response") {
        (Cow::Borrowed("CANCELED"), p.muted)
    } else if c.state == "interrupted" {
        (Cow::Borrowed("INTERRUPTED"), p.amber)
    } else if c.state == "unverified_response" {
        (Cow::Borrowed("UNVERIFIED"), p.amber)
    } else if is_abandoned {
        (Cow::Borrowed("ABANDONED"), abandoned_tone)
    } else if c.is_in_flight() {
        (Cow::Borrowed("LIVE"), p.teal)
    } else {
        (Cow::Owned(c.state.to_ascii_uppercase()), p.muted)
    };

    let border_col = if is_quota_or_429 || is_uncertain {
        p.coral.gamma_multiply(0.55)
    } else if is_colab_dc || is_abandoned {
        p.amber.gamma_multiply(0.45)
    } else {
        p.hairline
    };

    let effort_part = if c.effort != "default" && !c.effort.is_empty() {
        format!(" · {}", c.effort)
    } else {
        String::new()
    };
    let speed_part = if is_abandoned_prep || is_uncertain || (is_abandoned && c.elapsed_ms == 0) {
        String::new()
    } else {
        fmt_tok_s(c.measured_decode_tok_s, c.effective_output_tok_s())
            .map(|s| format!(" · {s}"))
            .unwrap_or_default()
    };
    let duration_str = if is_uncertain {
        if c.elapsed_ms > 0 {
            format!("{} (interrupted)", fmt_duration_ms(c.elapsed_ms))
        } else {
            "Crash-interrupted".to_owned()
        }
    } else if is_abandoned_prep {
        "Timed out".to_owned()
    } else if is_abandoned && c.elapsed_ms == 0 {
        "Abandoned".to_owned()
    } else {
        fmt_duration_ms(c.elapsed_ms)
    };
    let (cost_str, cost_hover, right_tone) = match item.cost_observation {
        CostObservation::MeasuredUsd(usd) => (
            format!("Measured {}", fmt_usd(usd)),
            format!("Measured spend (provider-reported): {}", fmt_usd(usd)),
            p.accent,
        ),
        CostObservation::EstimatedCatalogUsd { usd, source } => (
            format!("Est. {}", fmt_usd(usd)),
            format!("Estimated spend ({source}): {}", fmt_usd(usd)),
            p.accent,
        ),
        CostObservation::PlanIncluded => (
            "Plan / unbilled".to_owned(),
            "Plan-included / subscription or self-hosted tier (no direct per-call API charge reported)"
                .to_owned(),
            p.muted,
        ),
        CostObservation::ComputeUnits => (
            "Colab CU".to_owned(),
            "Billed in Google Colab Compute Units (no direct API token charge)".to_owned(),
            p.blue,
        ),
        CostObservation::LocalPowerOnly => (
            "Local power".to_owned(),
            "Self-hosted local inference (no API token charge; electricity only)".to_owned(),
            p.teal,
        ),
        CostObservation::Unknown { reason } => (
            "cost unknown".to_owned(),
            format!("Billed spend: unknown — {reason}"),
            p.amber,
        ),
    };
    let market_str = if c.tokens_reported {
        fmt_market_equiv_usd(item.market_equiv_usd, c.total_tokens, 0)
    } else {
        "unknown".to_owned()
    };
    let right_metrics_text = format!("{duration_str}{speed_part} · {cost_str} · mkt {market_str}");
    let meta_trail = format!("· {}{effort_part} · {}", c.model, c.kind.label());

    egui::Frame::new()
        .fill(p.panel)
        .stroke(Stroke::new(0.8_f32, border_col))
        .corner_radius(CornerRadius::same(7))
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let paint_left_badges = |ui: &mut Ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(
                    RichText::new(fmt_utc_datetime_sec(c.created_unix))
                        .monospace()
                        .size(11.0)
                        .color(p.muted),
                );
                let st_resp = badge(ui, st_label.as_ref(), st_tone, p);
                if is_uncertain {
                    st_resp.on_hover_text(
                        "Dispatched before crash — remote provider tokens & cost unknown",
                    );
                } else if is_abandoned_prep {
                    st_resp.on_hover_text("Preparation timed out before provider dispatch.");
                } else if is_abandoned && st_label == "ABANDONED" {
                    st_resp.on_hover_text("Invocation abandoned before provider completion.");
                } else if c.state == "probe_complete" {
                    st_resp.on_hover_text("Blind Twin rehearsal invocation (probe_complete).");
                } else if c.is_local_acp_velocity_pacing {
                    st_resp.on_hover_text(
                        "Local ToS velocity pacing backoff (rolling request budget reached; not an upstream rate-limit or quota error).",
                    );
                } else if c.is_local_acp_pacing {
                    st_resp.on_hover_text(
                        "Local ACP concurrency pacing backoff (all slots busy; not an upstream rate-limit or quota error).",
                    );
                } else if is_colab_dc {
                    st_resp.on_hover_text(
                        "Google Colab runtime or tunnel disconnect (not a 429 rate limit).",
                    );
                }
                badge(
                    ui,
                    item.billing_mode.short_badge(),
                    billing_color(item.billing_mode, p),
                    p,
                );
                if let Some(rt) = &c.colab_runtime {
                    let kind =
                        RemoteAcceleratorKind::from_variant_and_name(&rt.variant, &rt.accelerator);
                    let hw_tone = match kind {
                        RemoteAcceleratorKind::NvidiaGpu => p.blue,
                        RemoteAcceleratorKind::GoogleTpu => p.purple,
                        RemoteAcceleratorKind::CloudCpu => p.teal,
                    };
                    let hw_compact = format_colab_compact_badge(
                        kind,
                        &rt.accelerator,
                        rt.high_mem,
                        rt.engine.as_deref(),
                    );
                    let hw_full = format_colab_accelerator_headline(
                        kind,
                        &rt.accelerator,
                        rt.high_mem,
                        rt.memory_gb,
                    );
                    badge(ui, &hw_compact, hw_tone, p).on_hover_ui(|ui| {
                        let mut hw_tip = format!(
                            "Remote Colab runtime: {hw_full}\nTier: {}\nMemory: {}",
                            remote_hardware_tier_badge(kind, &rt.accelerator, rt.high_mem),
                            format_colab_memory_spec(
                                kind,
                                &rt.accelerator,
                                rt.memory_gb,
                                rt.system_ram_gb,
                            ),
                        );
                        if let Some(gpu_nm) = &rt.gpu_name {
                            hw_tip.push_str(&format!("\nDevice: {gpu_nm}"));
                        }
                        if let Some(sess) = &rt.session_name {
                            hw_tip.push_str(&format!("\nSession: {sess}"));
                        }
                        if let Some(br) = &rt.bridge_kind {
                            hw_tip.push_str(&format!("\nBridge: {br}"));
                        }
                        if let Some(rate) = rt.cu_rate_per_hour {
                            if rt.cu_rate_is_live {
                                hw_tip.push_str(&format!("\nBurn rate: {rate:.2} CU/hr (live)"));
                            } else {
                                hw_tip.push_str(&format!("\nBurn rate: ~{rate:.2} CU/hr (ref)"));
                            }
                        }
                        if let Some(bal) = rt.cu_balance_snapshot {
                            hw_tip.push_str(&format!("\nCU balance at call: {bal:.1} CU"));
                        }
                        ui.label(hw_tip);
                    });
                }
                let pid = persona_key(&c.actor, &c.actor_label);
                let sigil_col = paint_inline_persona_sigil(ui, pid, &c.actor_label, 16.0);
                ui.label(
                    design::semibold(&c.actor_label, 11.0_f32)
                        .color(p.ink_on(sigil_col, p.panel)),
                );
                ui.add(
                    egui::Label::new(
                        RichText::new(&meta_trail)
                            .monospace()
                            .size(11.0)
                            .color(p.muted),
                    )
                    .truncate(),
                )
                .on_hover_text(&meta_trail);
            };

            let paint_right_metrics = |ui: &mut Ui| {
                ui.label(
                    RichText::new(&right_metrics_text)
                        .monospace()
                        .size(11.0)
                        .color(p.ink_on(right_tone, p.panel)),
                )
                .on_hover_ui(|ui| {
                    ui.label(format!(
                        "{cost_hover}\nCommercial API market equiv: {market_str}\nElapsed: {}",
                        if is_uncertain && c.elapsed_ms == 0 {
                            "unknown".to_owned()
                        } else {
                            fmt_duration_ms(c.elapsed_ms)
                        },
                    ));
                });
            };

            if ui.available_width() >= 640.0 {
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        paint_right_metrics(ui);
                        ui.add_space(6.0);
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            paint_left_badges(ui);
                        });
                    });
                });
            } else {
                ui.horizontal_wrapped(|ui| {
                    paint_left_badges(ui);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        paint_right_metrics(ui);
                    });
                });
            }

            // Line 2: Full untruncated purpose + right-aligned account attribution
            let purpose_full = format!("Purpose: {} ({})", c.work_title, c.workspace_name);
            ui.horizontal(|ui| {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(&item.account_display)
                            .size(11.0)
                            .color(p.muted),
                    );
                    ui.add_space(8.0);
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&purpose_full).size(11.0).color(p.text),
                            )
                            .truncate(),
                        )
                        .on_hover_text(&purpose_full);
                    });
                });
            });

            if is_uncertain {
                ui.label(
                    RichText::new(
                        "Dispatched before crash — remote provider tokens & cost unknown",
                    )
                    .monospace()
                    .size(11.0)
                    .color(p.ink_on(uncertain_tone, p.panel)),
                );
            }
            if c.tokens_reported {
                let is_direct_usd = item.billing_mode == BillingMode::PayPerToken;
                let cache_part = if c.cache_reported && c.input_tokens > 0 {
                    let cache_pct =
                        (c.cached_input_tokens as f64 / c.input_tokens as f64) * 100.0;
                    let write_note = if c.cache_write_tokens > 0 {
                        format!(", {} write", compact_tokens(c.cache_write_tokens))
                    } else {
                        String::new()
                    };
                    if is_direct_usd && item.net_cache_savings_usd.abs() > 1e-9 {
                        format!(
                            "{} cached [{:.0}%{write_note}, est. cache {}]",
                            fmt_int(c.cached_input_tokens),
                            cache_pct,
                            fmt_nonzero_cache_usd(item.net_cache_savings_usd),
                        )
                    } else {
                        format!(
                            "{} cached [{:.0}%{write_note}]",
                            fmt_int(c.cached_input_tokens),
                            cache_pct,
                        )
                    }
                } else if c.cache_reported {
                    format!("{} cached [—]", fmt_int(c.cached_input_tokens))
                } else {
                    "cache —".to_owned()
                };
                let tok_resp = ui.label(
                    RichText::new(format!(
                        "Tokens: {} total ({} in · {cache_part} · {} out · {} reas)  [{}]",
                        fmt_int(c.total_tokens),
                        fmt_int(c.input_tokens),
                        fmt_int(c.output_tokens),
                        fmt_int(c.reasoning_tokens),
                        item.rate_source.label()
                    ))
                    .monospace()
                    .size(11.0)
                    .color(p.muted),
                );
                let has_cache_econ = item.gross_cache_read_savings_usd > 1e-9
                    || item.cache_write_surcharge_usd > 1e-9
                    || item.net_cache_savings_usd.abs() > 1e-9;
                if has_cache_econ {
                    tok_resp.on_hover_ui(|ui| {
                        if is_direct_usd {
                            ui.label(format!(
                                "Est. cache economics: gross read savings {} minus cache write surcharge {} = net {}",
                                fmt_est_cache_value_usd(item.gross_cache_read_savings_usd),
                                fmt_est_cache_value_usd(item.cache_write_surcharge_usd),
                                fmt_est_cache_value_usd(item.net_cache_savings_usd),
                            ));
                        } else if item.cache_write_surcharge_usd > 1e-9 {
                            ui.label(format!(
                                "Est. API cache value: {} (read {} − write {})\nHypothetical commercial API benchmark — no direct USD charge on {}.",
                                fmt_est_cache_value_usd(item.net_cache_savings_usd),
                                fmt_est_cache_value_usd(item.gross_cache_read_savings_usd),
                                fmt_est_cache_value_usd(item.cache_write_surcharge_usd),
                                item.billing_mode.short_badge(),
                            ));
                        } else {
                            ui.label(format!(
                                "Est. API cache value: {}\nHypothetical commercial API benchmark — no direct USD charge on {}.",
                                fmt_est_cache_value_usd(item.net_cache_savings_usd),
                                item.billing_mode.short_badge(),
                            ));
                        }
                    });
                }
            } else if !is_uncertain && is_abandoned && c.error_message.is_none() {
                let note = if is_abandoned_prep {
                    "Timed out before dispatch · preparation abandoned before reaching provider"
                } else {
                    "Abandoned before completion · no provider token usage recorded"
                };
                ui.label(
                    RichText::new(note)
                        .monospace()
                        .size(11.0)
                        .color(p.ink_on(abandoned_tone, p.panel)),
                );
            }
            if let Some(raw_bytes) = fmt_call_raw_bytes(c) {
                ui.label(
                    RichText::new(format!("Raw bytes: {raw_bytes}"))
                        .monospace()
                        .size(10.5)
                        .color(p.muted),
                );
            }
            if let Some(err) = &c.error_message {
                ui.add_space(2.0);
                let err_line = match c.http_status {
                    Some(s) if !c.is_local_acp_pacing => format!("HTTP {s} · {err}"),
                    _ => err.clone(),
                };
                let err_tone = if c.is_local_acp_pacing {
                    p.muted
                } else if is_colab_dc {
                    p.amber
                } else {
                    p.coral
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(err_line)
                            .monospace()
                            .size(11.0)
                            .color(p.ink_on(err_tone, p.panel)),
                    )
                    .wrap(),
                );
            }
            if let Some(rl) = &c.rate_limit {
                let mut parts = Vec::new();
                if let Some(rem) = &rl.remaining_requests {
                    parts.push(format!("req_rem={rem}"));
                }
                if let Some(rem) = &rl.remaining_tokens {
                    parts.push(format!("tok_rem={rem}"));
                }
                if let Some(ra) = &rl.retry_after {
                    parts.push(format!("retry_after={ra}"));
                }
                if !parts.is_empty() {
                    let rl_tone = if c.is_local_acp_pacing {
                        p.muted
                    } else {
                        p.amber
                    };
                    ui.label(
                        RichText::new(format!("Headers: {}", parts.join(" · ")))
                            .monospace()
                            .size(11.0)
                            .color(p.ink_on(rl_tone, p.panel)),
                    );
                }
            }
        });
}
