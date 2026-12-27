//! Creative Studio Observatory UI for the Live LLM API Tracker & Multi-Billing Economics Console.
//!
//! Signature visual instruments:
//! 1. Radial Instrument Cluster (Token Observatory + Optical Vernier 240° Cache Dial + Spend/Value Bridge with Burn-Rate Sparklines)
//! 2. Interactive 3-Column Sankey Flow Ribbon (`Account → Model → Purpose / Task`) with cubic Bézier curves
//! 3. Per-Persona Cost & Efficiency Constellation + Latency & Decode-Speed Micro-Histogram
//! 4. Clickable Daily Activity Strip + Real-Date Chronological Usage & Cache Efficiency Timeline
//! 5. Dedicated `Accounts & Purposes` Ledger + Live Hardware Vitals Telemetry Dock (`Economics & Hosting`)

mod accounts;
mod breakdown;
mod calls;
mod charts;
mod economics;
mod fmt;
mod observatory;

pub use fmt::{
    compact_tokens, fmt_bytes_compact, fmt_duration_ms, fmt_hours_human, fmt_int, fmt_usd,
    fmt_usd_rate, fmt_usd_short,
};

use self::fmt::{
    badge, clip_str, fmt_billed_usd, fmt_billed_usd_short, fmt_colab_cu_compact,
    fmt_market_equiv_usd, fmt_market_equiv_usd_short, fmt_tokens_with_unknown, plural,
    segmented_tabs_tagged,
};
use super::{
    pricing::now_unix,
    store::{
        fmt_relative_age, fmt_span, fmt_utc_date, topbar_colab_hint, topbar_local_hint,
        TimeWindow, TrackerRollup, TrackerScope,
    },
    TopBarSummary, TrackerAction, TrackerController, TrackerTab,
};
use crate::desktop::{design, theme};
use eframe::egui::{
    self, pos2, vec2, Align, Color32, CornerRadius, FontId, Layout, RichText, Sense, Stroke,
    StrokeKind, Ui,
};
use std::path::PathBuf;

const AUDIT_REFRESH_KEY: &str = "llm-tracker/audit-refresh-pending";

/// Consume a pending top-bar Refresh request directed at the `Receipt Audit` tab.
pub(crate) fn take_audit_refresh_request(ctx: &egui::Context) -> bool {
    let id = egui::Id::new(AUDIT_REFRESH_KEY);
    ctx.data_mut(|d| {
        let pending = d.get_temp::<bool>(id).unwrap_or(false);
        if pending {
            d.insert_temp(id, false);
        }
        pending
    })
}

// ───────────────────────────── Always-Visible Top Bar Pill ─────────────────────────────

pub fn paint_topbar_pill(
    ui: &mut Ui,
    summary: &TopBarSummary,
    global_label: bool,
    compact: bool,
    p: theme::Palette,
    dark: bool,
) -> bool {
    super::register_repaint_ctx(ui.ctx());
    let colab_low_cu = summary.colab_low_cu_alert;
    let actionable_alert = summary.has_actionable_quota_alert(global_label);
    let alert_is_disconnect = !colab_low_cu
        && !global_label
        && summary.active_quota_alert.as_deref().is_some_and(|msg| {
            let low = msg.to_ascii_lowercase();
            low.contains("502") || low.contains("disconnect")
        });
    let has_alert = actionable_alert || alert_is_disconnect;
    let alert_tone = if alert_is_disconnect { p.amber } else { p.coral };
    let local_hint = topbar_local_hint(global_label, summary.calls, summary.total_tokens);
    let colab_hint = topbar_colab_hint(global_label, summary.calls, summary.total_tokens);
    let is_local_only = local_hint.is_some_and(|h| h.local_only);
    let is_local_empty = local_hint.is_some_and(|h| h.local_configured_empty);
    let is_colab_only = colab_hint.as_ref().is_some_and(|h| h.colab_only);
    let is_colab_empty = colab_hint.as_ref().is_some_and(|h| h.colab_configured_empty);
    let is_open_weight = summary.is_open_weight_zero_billed();
    let colab_bal = summary
        .colab_live_balance_cu
        .or_else(|| colab_hint.as_ref().and_then(|h| h.live_balance_cu))
        .filter(|b| b.is_finite());
    let colab_est_cu = if summary.colab_estimated_cu_burned.is_finite()
        && summary.colab_estimated_cu_burned > 0.005
    {
        summary.colab_estimated_cu_burned
    } else {
        0.0
    };
    let colab_est_str = (colab_est_cu > 0.005).then(|| fmt_colab_cu_compact(colab_est_cu));
    let is_colab_billed = is_colab_only
        || (summary.has_data
            && summary.actual_usd <= 0.0005
            && colab_est_cu > 0.005
            && summary.open_weight_tokens.saturating_mul(2) >= summary.total_tokens);
    let has_unknown_cost = summary.unreported_cost_calls > 0 && !is_colab_billed;
    let tok_label = fmt_tokens_with_unknown(summary.total_tokens, summary.unreported_token_calls);
    let tone = if has_alert {
        alert_tone
    } else if has_unknown_cost {
        p.amber
    } else if summary.has_data && is_colab_billed {
        p.blue
    } else if summary.has_data {
        p.teal
    } else if is_colab_empty {
        p.blue
    } else {
        p.muted
    };

    let text = if has_alert {
        if colab_low_cu {
            if compact {
                colab_bal
                    .map(|bal| format!("Low CU · {bal:.1}"))
                    .unwrap_or_else(|| format!("Low CU · {tok_label}"))
            } else {
                colab_bal
                    .map(|bal| format!("Low Colab CU · {bal:.1} CU left"))
                    .unwrap_or_else(|| format!("Low Colab CU · {tok_label} tok"))
            }
        } else if alert_is_disconnect {
            format!("502 disconnect · {tok_label}")
        } else if compact {
            format!("Quota alert · {tok_label}")
        } else if summary.actual_usd > 0.0005 || has_unknown_cost {
            format!(
                "Quota alert · {tok_label} tok · {} billed",
                fmt_billed_usd_short(summary.actual_usd, summary.unreported_cost_calls)
            )
        } else {
            format!("Quota alert · {tok_label} tok")
        }
    } else if !summary.has_data {
        if is_colab_empty {
            if let Some(cu) = colab_bal {
                if compact {
                    format!("Colab · {cu:.1} CU")
                } else {
                    format!("Colab · 0 tok · {cu:.1} CU")
                }
            } else if global_label {
                "Colab Tracker".to_owned()
            } else {
                "Colab · 0 tok".to_owned()
            }
        } else if is_local_empty {
            if global_label {
                "Local Tracker".to_owned()
            } else {
                "Local · 0 tok".to_owned()
            }
        } else if global_label {
            "API Tracker".to_owned()
        } else {
            "API · 0 tok".to_owned()
        }
    } else if compact {
        if is_colab_billed {
            match (colab_est_str.as_deref(), colab_bal) {
                (Some(est), Some(bal)) => {
                    format!("Colab · {tok_label} · ~{est} CU · {bal:.1} left")
                }
                (None, Some(bal)) => format!("Colab · {tok_label} · {bal:.1} CU left"),
                (Some(est), None) => format!("Colab · {tok_label} · ~{est} CU"),
                (None, None) => format!("Colab · {tok_label}"),
            }
        } else if is_local_only && !has_unknown_cost {
            format!("Local · {tok_label}")
        } else if is_open_weight {
            format!("Open-weight · {tok_label}")
        } else {
            let prefix = if global_label { "API " } else { "" };
            if has_unknown_cost {
                format!(
                    "{prefix}{tok_label} · {}",
                    fmt_billed_usd_short(summary.actual_usd, summary.unreported_cost_calls)
                )
            } else if summary.actual_usd > 0.0005 {
                format!("{prefix}{tok_label} · {}", fmt_usd_short(summary.actual_usd))
            } else if summary.unreported_token_calls > 0 && summary.total_tokens == 0 {
                format!("{prefix}tokens unknown (+{} unk)", summary.unreported_token_calls)
            } else if summary.unreported_token_calls > 0 {
                if summary.market_equiv_usd >= 0.001 {
                    format!(
                        "{prefix}{tok_label} · ~{} +{} unk",
                        fmt_usd_short(summary.market_equiv_usd),
                        summary.unreported_token_calls,
                    )
                } else if summary.market_equiv_usd > 1e-9 {
                    format!(
                        "{prefix}{tok_label} · <$0.001 +{} unk",
                        summary.unreported_token_calls,
                    )
                } else {
                    format!("{prefix}{tok_label} · +{} unk", summary.unreported_token_calls)
                }
            } else if summary.market_equiv_usd > 1e-9 {
                format!(
                    "{prefix}{tok_label} · {}",
                    fmt_market_equiv_usd_short(
                        summary.market_equiv_usd,
                        summary.total_tokens,
                        0,
                    )
                )
            } else {
                format!("{prefix}{tok_label}")
            }
        }
    } else {
        let cache_part = summary
            .cache_hit_pct
            .map(|pct| format!(" · {:.0}% cache", pct))
            .unwrap_or_default();
        if is_colab_billed {
            match (colab_est_str.as_deref(), colab_bal) {
                (Some(est), Some(bal)) => {
                    format!("Colab · {tok_label} tok{cache_part} · ~{est} CU · {bal:.1} left")
                }
                (None, Some(bal)) => {
                    format!("Colab · {tok_label} tok{cache_part} · {bal:.1} CU left")
                }
                (Some(est), None) => {
                    format!("Colab · {tok_label} tok{cache_part} · ~{est} CU")
                }
                (None, None) => format!("Colab · {tok_label} tok{cache_part}"),
            }
        } else if is_local_only && !has_unknown_cost {
            format!("Local · {tok_label} tok{cache_part}")
        } else if is_open_weight {
            format!("Open-weight · {tok_label} tok{cache_part}")
        } else {
            let prefix = if global_label { "API · " } else { "" };
            let cost_part = if has_unknown_cost {
                fmt_billed_usd_short(summary.actual_usd, summary.unreported_cost_calls)
            } else if summary.actual_usd > 0.0005
                && (summary.actual_usd - summary.market_equiv_usd).abs() < 0.01
            {
                fmt_usd_short(summary.actual_usd)
            } else {
                let actual_label =
                    if summary.actual_usd <= 1e-9 && summary.measured_cost_calls == 0 {
                        "unbilled".to_owned()
                    } else if summary.actual_usd > 1e-9 && summary.actual_usd < 0.001 {
                        "<$0.001".to_owned()
                    } else {
                        fmt_usd_short(summary.actual_usd)
                    };
                let mkt_short = fmt_market_equiv_usd_short(
                    summary.market_equiv_usd,
                    summary.total_tokens,
                    summary.unreported_token_calls,
                );
                if mkt_short == "—" {
                    actual_label
                } else {
                    format!("{actual_label} / {mkt_short} eq")
                }
            };
            format!("{prefix}{tok_label} tok{cache_part} · {cost_part}")
        }
    };

    let fill = if has_alert {
        p.panel
            .lerp_to_gamma(alert_tone, if dark { 0.22 } else { 0.14 })
    } else if summary.has_data && is_colab_billed {
        p.panel
            .lerp_to_gamma(p.blue, if dark { 0.14 } else { 0.09 })
    } else if summary.has_data {
        p.panel
            .lerp_to_gamma(p.teal, if dark { 0.10 } else { 0.07 })
    } else {
        p.field
    };
    let border = if has_alert {
        alert_tone.gamma_multiply(0.72)
    } else if summary.has_data && is_colab_billed {
        p.blue.gamma_multiply(0.55)
    } else if summary.has_data {
        p.teal.gamma_multiply(0.45)
    } else {
        p.border
    };

    let label_for_a11y = text.clone();
    let galley = ui
        .painter()
        .layout_no_wrap(text, FontId::monospace(11.0), Color32::PLACEHOLDER);
    let w = (galley.size().x + 28.0).ceil();
    let pill_h = if global_label { 26.0_f32 } else { 24.0_f32 };
    let pill_r = if global_label { 13 } else { 11 };
    let (rect, resp) = ui.allocate_exact_size(vec2(w, pill_h), Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::WidgetType::Button,
            ui.is_enabled(),
            label_for_a11y.clone(),
        )
    });
    let bg = if resp.hovered() {
        fill.lerp_to_gamma(p.hover, 0.45)
    } else {
        fill
    };
    let ink = if has_alert {
        p.ink_on(alert_tone, bg)
    } else if summary.has_data {
        p.ink_on(p.text, bg)
    } else {
        p.ink_on(p.muted, bg)
    };
    let dot_col = p.ink_on(if has_alert { alert_tone } else { tone }, bg);
    ui.painter().rect(
        rect,
        CornerRadius::same(pill_r),
        bg,
        Stroke::new(if has_alert { 1.15_f32 } else { 0.85_f32 }, border),
        StrokeKind::Inside,
    );
    let dot_c = pos2(rect.left() + 11.0, rect.center().y);
    if has_alert {
        ui.painter().circle_stroke(
            dot_c,
            5.4,
            Stroke::new(1.15_f32, dot_col.gamma_multiply(0.85)),
        );
    }
    ui.painter().circle_filled(dot_c, 3.2, dot_col);
    ui.painter().galley(
        pos2(rect.left() + 20.0, rect.center().y - galley.size().y * 0.5),
        galley,
        ink,
    );

    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_ui(|ui| {
            let title = if is_colab_billed || is_colab_empty {
                "Live Google Colab CLI Tracker"
            } else if is_local_only || is_local_empty {
                "Live Local LLM Tracker"
            } else if is_open_weight {
                "Live Open-Weight LLM Tracker"
            } else {
                "Live LLM API Tracker"
            };
            let spend_label = if is_colab_billed
                || is_colab_empty
                || is_local_only
                || is_local_empty
                || is_open_weight
            {
                "Direct API billed"
            } else {
                "Actual paid"
            };
            let tokens_tip = if summary.unreported_token_calls > 0 && summary.total_tokens == 0 {
                format!(
                    "unknown ({} {} unreported)",
                    summary.unreported_token_calls,
                    plural(summary.unreported_token_calls, "call", "calls")
                )
            } else if summary.unreported_token_calls > 0 {
                format!(
                    "{} (+ {} {} unreported)",
                    fmt_int(summary.total_tokens),
                    summary.unreported_token_calls,
                    plural(summary.unreported_token_calls, "call", "calls")
                )
            } else {
                fmt_int(summary.total_tokens)
            };
            let actual_tip = if is_colab_billed && summary.actual_usd <= 1e-9 {
                if colab_est_cu > 0.005 {
                    format!("~{colab_est_cu:.2} CU (Colab compute)")
                } else {
                    "Colab compute (no direct USD API charge)".to_owned()
                }
            } else if summary.actual_usd <= 1e-9
                && summary.measured_cost_calls == 0
                && summary.unreported_cost_calls == 0
            {
                "unbilled / plan".to_owned()
            } else {
                fmt_billed_usd(summary.actual_usd, summary.unreported_cost_calls)
            };
            let spend_detail = if summary.measured_cost_calls > 0 || summary.estimated_usd > 1e-9 {
                format!(
                    " (measured {} across {} {}, est. {})",
                    fmt_usd(summary.measured_usd),
                    fmt_int(summary.measured_cost_calls),
                    plural(summary.measured_cost_calls, "call", "calls"),
                    fmt_usd(summary.estimated_usd),
                )
            } else {
                String::new()
            };
            let mut tip = format!(
                "{title} ({} {})\nTokens: {tokens_tip}\n{spend_label}: {actual_tip}{spend_detail}\nCommercial API market value (hypothetical): {}",
                fmt_int(summary.calls),
                plural(summary.calls, "call", "calls"),
                fmt_market_equiv_usd(
                    summary.market_equiv_usd,
                    summary.total_tokens,
                    summary.unreported_token_calls,
                ),
            );
            if summary.uncertain_calls > 0 {
                tip.push_str(&format!(
                    "\nUncertain (Lane C): {} {} dispatched before crash — remote tokens & cost unknown",
                    summary.uncertain_calls,
                    plural(summary.uncertain_calls, "call", "calls"),
                ));
            }
            if summary.prompt_bytes > 0
                || summary.request_bytes > 0
                || summary.schema_bytes > 0
                || summary.stream_bytes > 0
            {
                let mut byte_parts = Vec::new();
                if summary.prompt_bytes > 0 {
                    byte_parts.push(format!("{} prompt", fmt_bytes_compact(summary.prompt_bytes)));
                }
                if summary.request_bytes > 0 {
                    byte_parts.push(format!("{} req", fmt_bytes_compact(summary.request_bytes)));
                }
                if summary.schema_bytes > 0 {
                    byte_parts.push(format!("{} schema", fmt_bytes_compact(summary.schema_bytes)));
                }
                if summary.stream_bytes > 0 {
                    byte_parts.push(format!("{} stream", fmt_bytes_compact(summary.stream_bytes)));
                }
                tip.push_str(&format!("\nRaw bytes: {}", byte_parts.join(" · ")));
            }
            if is_colab_only || is_colab_empty || colab_bal.is_some() || colab_est_cu > 0.005 {
                if let Some(h) = &colab_hint {
                    if let Some(accel) = &h.accelerator_label {
                        tip.push_str(&format!("\nColab runtime: {accel}"));
                    }
                }
                if let Some(obs) = summary
                    .colab_observed_cu_delta
                    .filter(|d| d.is_finite() && *d > 0.005 && (*d - colab_est_cu).abs() > 0.01)
                {
                    tip.push_str(&format!("\nObserved Colab CU delta: {obs:.2} CU"));
                }
                if colab_est_cu > 0.005 {
                    tip.push_str(&format!(
                        "\nEstimated Colab CU burned: ~{colab_est_cu:.2} CU"
                    ));
                }
                if let Some(bal) = colab_bal {
                    tip.push_str(&format!("\nLive Colab CU balance: {bal:.1} CU"));
                }
                if let Some(h) = &colab_hint {
                    if let Some(rate) = h
                        .live_consumption_rate_hourly
                        .filter(|r| r.is_finite() && *r > 0.0)
                    {
                        tip.push_str(&format!("\nLive Colab burn rate: {rate:.2} CU/hr"));
                    }
                    if let Some(tps) = h.colab_tok_s {
                        tip.push_str(&format!("\nColab throughput: {tps:.1} tok/s"));
                    }
                }
            }
            if is_local_only {
                if let Some(h) = local_hint {
                    tip.push_str(&format!(
                        "\nEstimated local electricity: {}",
                        fmt_usd(h.local_power_usd)
                    ));
                    if let Some(tps) = h.local_tok_s {
                        tip.push_str(&format!("\nLocal throughput: {tps:.1} tok/s"));
                    }
                }
            }
            if let Some(pct) = summary.cache_hit_pct {
                tip.push_str(&format!("\nPrompt cache hit: {pct:.1}%"));
            }
            if !is_colab_only && !is_colab_empty && !is_open_weight {
                if let Some((used, cap, hit)) = summary.free_reqs_today {
                    let note = if hit && used < cap {
                        format!(
                            "{cap}/{cap} DAILY CAP REACHED ({used} logged here · resets 00:00 UTC)"
                        )
                    } else if hit {
                        format!("{cap}+/{cap} DAILY CAP REACHED (resets 00:00 UTC)")
                    } else {
                        format!("{used}/{cap}")
                    };
                    tip.push_str(&format!("\nOpenRouter free tier today (UTC): {note}"));
                }
            }
            if colab_low_cu {
                if let Some(bal) = colab_bal {
                    tip.push_str(&format!(
                        "\n\nLOW COLAB CU BALANCE:\nOnly {bal:.1} Compute Units remaining."
                    ));
                }
            }
            if summary.fabric_breaker_count > 0 || summary.fabric_cooldown_count > 0 {
                let mut parts = Vec::new();
                if summary.fabric_breaker_count > 0 {
                    parts.push(format!(
                        "{} circuit {}",
                        summary.fabric_breaker_count,
                        plural(summary.fabric_breaker_count as u64, "breaker", "breakers"),
                    ));
                }
                if summary.fabric_cooldown_count > 0 {
                    parts.push(format!(
                        "{} {}",
                        summary.fabric_cooldown_count,
                        plural(summary.fabric_cooldown_count as u64, "cooldown", "cooldowns"),
                    ));
                }
                let surfaces_note = if summary.fabric_alert_surfaces.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", summary.fabric_alert_surfaces.join(", "))
                };
                tip.push_str(&format!(
                    "\nFabric safety (fabric.sqlite): {}{surfaces_note}",
                    parts.join(" · "),
                ));
            }
            if let Some(alert) = &summary.active_quota_alert {
                let prov = summary
                    .active_quota_provider
                    .as_deref()
                    .unwrap_or("Account");
                if has_alert && !colab_low_cu {
                    let heading = if alert_is_disconnect {
                        "ACTIVE COLAB DISCONNECT"
                    } else {
                        "ACTIVE QUOTA ALERT"
                    };
                    tip.push_str(&format!("\n\n{heading} ({prov}):\n{alert}"));
                } else {
                    tip.push_str(&format!("\n\nProvider note ({prov}):\n{alert}"));
                }
            }
            tip.push_str("\n\nClick to inspect Accounts, Purposes, Timelines & Economics");
            ui.label(tip);
        })
        .clicked()
}

// ───────────────────────────── Full Observatory Console ─────────────────────────────

pub fn show_console(
    ui: &mut Ui,
    ctrl: &mut TrackerController,
    has_workspace_context: bool,
    has_audit_tab: bool,
) -> (Vec<TrackerAction>, bool) {
    ctrl.bind_repaint_ctx(ui.ctx());
    let p = theme::palette(ui);
    let mut actions = Vec::new();

    let (true_429_count, colab_dc_count, failed_count) = ctrl
        .rollup
        .as_ref()
        .map(|r| {
            (
                r.total.rate_limited_429.max(r.total.quota_hits),
                r.total.colab_disconnects,
                r.total.provider_failed,
            )
        })
        .unwrap_or((0, 0, 0));
    let call_err_count = failed_count.max(true_429_count.saturating_add(colab_dc_count));
    let acct_count = ctrl
        .rollup
        .as_ref()
        .map(|r| r.accounts.len())
        .unwrap_or(0);
    let active_true_quota_now = ctrl.rollup.as_ref().is_some_and(|r| {
        r.quota_alerts
            .iter()
            .any(|a| a.active_now && !a.is_colab_disconnect && a.http_status != 502)
    });
    let active_colab_dc_now = ctrl.rollup.as_ref().is_some_and(|r| {
        r.quota_alerts
            .iter()
            .any(|a| a.active_now && (a.is_colab_disconnect || a.http_status == 502))
    });

    if ctrl.tab == TrackerTab::Audit && (!has_workspace_context || !has_audit_tab) {
        ctrl.tab = TrackerTab::Overview;
    }

    // Layer 1: Unified Primary Navigation (`segmented_tabs_tagged`) + Compact Right Actions
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
        let acct_badge_str = (acct_count > 0).then(|| acct_count.to_string());
        let calls_badge_str = (call_err_count > 0).then(|| format!("{call_err_count} err"));
        let calls_badge_tone = if true_429_count > 0 {
            Some(p.coral)
        } else if colab_dc_count > 0 || call_err_count > 0 {
            Some(p.amber)
        } else {
            None
        };
        let acct_tag = acct_badge_str.as_deref().map(|s| (s, None));
        let calls_tag = calls_badge_str.as_deref().map(|s| (s, calls_badge_tone));
        let tabs: Vec<(TrackerTab, &str, Option<(&str, Option<Color32>)>)> =
            if has_workspace_context && has_audit_tab {
                vec![
                    (TrackerTab::Overview, "Observatory", None),
                    (TrackerTab::Accounts, "Accounts", acct_tag),
                    (TrackerTab::Breakdown, "Breakdown", None),
                    (TrackerTab::Economics, "Economics", None),
                    (TrackerTab::Calls, "Calls", calls_tag),
                    (TrackerTab::Audit, "Receipt Audit", None),
                ]
            } else {
                vec![
                    (TrackerTab::Overview, "Observatory", None),
                    (TrackerTab::Accounts, "Accounts", acct_tag),
                    (TrackerTab::Breakdown, "Breakdown", None),
                    (TrackerTab::Economics, "Economics", None),
                    (TrackerTab::Calls, "Calls", calls_tag),
                ]
            };
        let active_tone = if ctrl.tab == TrackerTab::Calls && active_true_quota_now {
            Some(p.coral)
        } else if ctrl.tab == TrackerTab::Calls && active_colab_dc_now {
            Some(p.amber)
        } else {
            Some(p.accent)
        };
        if segmented_tabs_tagged(
            ui,
            "llm-tracker-primary-tabs",
            &mut ctrl.tab,
            &tabs,
            active_tone,
        ) {
            ui.ctx().request_repaint();
        }
        if active_true_quota_now {
            badge(ui, "429 ACTIVE", p.coral, p);
        } else if active_colab_dc_now {
            badge(ui, "502 DISCONNECT", p.amber, p);
        }

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let refresh_tip = if ctrl.tab == TrackerTab::Audit {
                "Reload receipt audit, workspace storage, and SQLite telemetry"
            } else {
                "Reload SQLite telemetry, live market pricing, and provider quota"
            };
            if theme::ghost_btn(ui, "Refresh")
                .on_hover_text(refresh_tip)
                .clicked()
            {
                ctrl.force_refresh();
                if ctrl.tab == TrackerTab::Audit {
                    ui.ctx()
                        .data_mut(|d| d.insert_temp(egui::Id::new(AUDIT_REFRESH_KEY), true));
                }
            }
            if has_workspace_context
                && theme::tinted_btn(ui, "Provider settings", p.accent)
                    .on_hover_text("Switch provider, API key, or per-persona model")
                    .clicked()
            {
                actions.push(TrackerAction::OpenConnectionSettings);
            }
        });
    });

    ui.add_space(6.0);

    if ctrl.tab == TrackerTab::Audit {
        return (actions, true);
    }

    // Layer 2: Sleek Frameless Hairline Scope + Time Window Row
    let rollup_opt = ctrl.rollup.clone();
    show_unified_context_strip(ui, ctrl, rollup_opt.as_deref(), p);
    ui.add_space(10.0);

    let Some(rollup) = rollup_opt else {
        ui.ctx()
            .request_repaint_after(design::calm_animation_interval(120));
        ui.add_space(16.0);
        design::state_card(
            ui,
            design::StateKind::Loading,
            "Scanning workspace LLM telemetry",
            "Reading SQLite invocations, normalizing prompt cache accounting, and resolving commercial rates in the background…",
            |_| {},
        );
        return (actions, false);
    };

    if ctrl.tab == TrackerTab::Calls {
        calls::show_calls_tab(ui, ctrl, &rollup, p);
        return (actions, false);
    }

    if ctrl.tab == TrackerTab::Economics {
        economics::show_economics_tab(ui, ctrl, &rollup, p);
        return (actions, false);
    }

    egui::ScrollArea::vertical()
        .id_salt(("llm-tracker-body", ctrl.tab as u8))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            match ctrl.tab {
                TrackerTab::Overview => {
                    observatory::show_observatory_tab(
                        ui,
                        ctrl,
                        &rollup,
                        has_workspace_context,
                        has_audit_tab,
                        p,
                        &mut actions,
                    );
                }
                TrackerTab::Accounts => {
                    accounts::show_accounts_and_purposes_tab(ui, ctrl, &rollup, p);
                }
                TrackerTab::Breakdown => {
                    breakdown::show_breakdown_tab(ui, ctrl, &rollup, p, &mut actions);
                }
                TrackerTab::Economics | TrackerTab::Calls | TrackerTab::Audit => {}
            }
            ui.add_space(16.0);
        });

    (actions, false)
}

/// Match a tracker provider label + billing mode to its `fabric.sqlite` safety snapshot.
pub(super) fn match_fabric_surface<'a>(
    surfaces: &'a [ai_personas::fabric::SurfaceSafetySnapshot],
    provider_label: &str,
    billing_mode: super::pricing::BillingMode,
) -> Option<&'a ai_personas::fabric::SurfaceSafetySnapshot> {
    use super::pricing::BillingMode;
    use ai_personas::fabric::PoolSurfaceKind;

    let low = provider_label.trim().to_ascii_lowercase();
    let target = if low.contains("antigravity") || low.contains("agy") {
        Some(PoolSurfaceKind::Antigravity)
    } else if low.contains("gemini cli") || low.contains("gemini_cli") || low.contains("gemini-cli") {
        Some(PoolSurfaceKind::GeminiCli)
    } else if low.contains("gemini browser")
        || low.contains("gemini_web")
        || low.contains("browser_acp")
        || low.contains("browser acp")
    {
        Some(PoolSurfaceKind::GeminiWebTasks)
    } else if low.contains("opencode") {
        Some(PoolSurfaceKind::OpenCode)
    } else if low.contains("acp") && low.contains("claude") {
        Some(PoolSurfaceKind::ClaudeSubscription)
    } else if low.contains("acp") && low.contains("codex") {
        Some(PoolSurfaceKind::CodexAcp)
    } else if low.contains("chatgpt") || low.contains("openai oauth") {
        Some(PoolSurfaceKind::ChatgptCodexResponses)
    } else if low.contains("openrouter") {
        Some(PoolSurfaceKind::OpenRouterApi)
    } else if low.contains("anthropic") {
        Some(PoolSurfaceKind::AnthropicApiKey)
    } else if low.contains("gemini") {
        Some(PoolSurfaceKind::GeminiApiCredits)
    } else if low.contains("openai") {
        Some(PoolSurfaceKind::PlatformApi)
    } else if low.contains("colab") || billing_mode == BillingMode::ColabCompute {
        Some(PoolSurfaceKind::ColabCu)
    } else if low.contains("local") || billing_mode == BillingMode::LocalSelfHosted {
        Some(PoolSurfaceKind::LocalLlm)
    } else if low.contains("remote") {
        Some(PoolSurfaceKind::RemoteEndpoint)
    } else {
        None
    }?;
    surfaces.iter().find(|s| s.surface == target)
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct FabricTooltipContext<'a> {
    pub delegated_counts: Option<(u64, u64)>,
    pub routing_strategy: Option<&'a str>,
    pub browser_plan_tier: Option<&'a str>,
    pub browser_budget_preset: Option<&'a str>,
    pub browser_budget: Option<&'a ai_personas::fabric::BrowserBudgetSnapshot>,
}

pub(super) fn fabric_tooltip_ctx<'a>(
    r: &'a TrackerRollup,
    surface_slug: &str,
) -> FabricTooltipContext<'a> {
    FabricTooltipContext {
        delegated_counts: r.delegated_by_surface.get(surface_slug).copied(),
        routing_strategy: r.fabric_routing_strategy.as_deref(),
        browser_plan_tier: r.browser_plan_tier.as_deref(),
        browser_budget_preset: r.browser_budget_preset.as_deref(),
        browser_budget: r.browser_budget.as_ref(),
    }
}

fn title_case_slug(raw: &str) -> String {
    raw.split(['_', '-', ' '])
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str().to_ascii_lowercase()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) fn fmt_routing_strategy_label(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "max_value" | "maxvalue" => "Max Value".to_owned(),
        "balanced" => "Balanced".to_owned(),
        "zero_retention" | "zeroretention" | "private_only" | "confidential" => {
            "Zero-Retention".to_owned()
        }
        "low_latency" | "latency" | "fastest" => "Low Latency".to_owned(),
        "lowest_cost" | "cost_minimizing" | "cheapest" => "Lowest Cost".to_owned(),
        _ => title_case_slug(raw),
    }
}

fn fmt_browser_plan_tier_label(raw: &str) -> Option<String> {
    let norm = raw.trim().to_ascii_lowercase().replace('-', "_");
    match norm.as_str() {
        "" | "unknown" | "none" => None,
        "ultra" | "ai_ultra" | "google_ai_ultra" | "gemini_ultra" => Some("Ultra".to_owned()),
        "pro" | "ai_pro" | "google_ai_pro" | "gemini_pro" | "advanced" | "gemini_advanced" => {
            Some("Pro".to_owned())
        }
        "free" | "standard" => Some("Free".to_owned()),
        _ => Some(title_case_slug(raw)),
    }
}

fn fmt_browser_budget_preset_label(raw: &str) -> Option<String> {
    let norm = raw.trim().to_ascii_lowercase().replace('-', "_");
    match norm.as_str() {
        "" | "none" => None,
        "power" | "high" | "aggressive" => Some("Power".to_owned()),
        "balanced" | "normal" | "standard" | "default" => Some("Balanced".to_owned()),
        "conservative" | "gentle" | "safe" | "low" => Some("Conservative".to_owned()),
        "auto" => Some("Auto".to_owned()),
        _ => Some(title_case_slug(raw)),
    }
}

pub(super) fn fmt_browser_tier_preset_pair(
    tier: Option<&str>,
    preset: Option<&str>,
) -> Option<String> {
    let t = tier.and_then(fmt_browser_plan_tier_label);
    let pr = preset.and_then(fmt_browser_budget_preset_label);
    match (t, pr) {
        (Some(t), Some(pr)) => Some(format!("{t} · {pr}")),
        (Some(t), None) => Some(t),
        (None, Some(pr)) => Some(pr),
        (None, None) => None,
    }
}

pub(super) fn browser_budget_counts(
    snap: Option<&ai_personas::fabric::SurfaceSafetySnapshot>,
    budget: Option<&ai_personas::fabric::BrowserBudgetSnapshot>,
) -> (u32, u32, u32, u32) {
    if let Some(b) = budget {
        let h_used = snap.map_or(b.hourly_used, |s| s.used_last_hour.max(b.hourly_used));
        let d_used = snap.map_or(b.daily_used, |s| s.used_last_day.max(b.daily_used));
        let h_cap = if b.hourly_cap > 0 {
            b.hourly_cap
        } else {
            snap.and_then(|s| s.envelope.max_requests_per_hour)
                .unwrap_or(0)
        };
        let d_cap = if b.daily_cap > 0 {
            b.daily_cap
        } else {
            snap.and_then(|s| s.envelope.max_requests_per_day)
                .unwrap_or(0)
        };
        (h_used, h_cap, d_used, d_cap)
    } else if let Some(s) = snap {
        (
            s.used_last_hour,
            s.envelope.max_requests_per_hour.unwrap_or(0),
            s.used_last_day,
            s.envelope.max_requests_per_day.unwrap_or(0),
        )
    } else {
        (0, 0, 0, 0)
    }
}

pub(super) fn browser_profile_tooltip(ctx: &FabricTooltipContext<'_>, now: u64) -> String {
    use super::store::fmt_fabric_remaining;
    let mut lines = vec!["Browser ACP Budget Profile".to_owned()];
    if let Some(t) = ctx.browser_plan_tier.and_then(fmt_browser_plan_tier_label) {
        lines.push(format!("Detected plan tier: {t}"));
    }
    if let Some(pr) = ctx
        .browser_budget_preset
        .and_then(fmt_browser_budget_preset_label)
    {
        lines.push(format!("Effective budget preset: {pr}"));
    }
    if let Some(b) = ctx.browser_budget {
        lines.push(format!(
            "Rolling usage: {}/{} /hr · {}/{} /day",
            b.hourly_used, b.hourly_cap, b.daily_used, b.daily_cap
        ));
        let spacing = u64::from(b.min_spacing_secs);
        if spacing > 0 {
            lines.push(format!(
                "Min launch spacing: {}",
                fmt_fabric_remaining(spacing)
            ));
        }
        if let Some(slot_ts) = b.next_budget_slot_unix.filter(|&ts| ts > now) {
            lines.push(format!(
                "Next budget slot: in {}",
                fmt_fabric_remaining(slot_ts.saturating_sub(now))
            ));
        } else if let Some(allow_ts) = b.next_allowed_unix.filter(|&ts| ts > now) {
            lines.push(format!(
                "Next allowed launch: in {}",
                fmt_fabric_remaining(allow_ts.saturating_sub(now))
            ));
        }
        if let Some(br_ts) = b.breaker_until_unix.filter(|&ts| ts > now) {
            let reason = b
                .breaker_reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("active circuit breaker");
            lines.push(format!(
                "Circuit breaker ({} left): {reason}",
                fmt_fabric_remaining(br_ts.saturating_sub(now))
            ));
        }
    }
    lines.join("\n")
}

pub(super) fn surface_safety_tooltip(
    snap: &ai_personas::fabric::SurfaceSafetySnapshot,
    ctx: &FabricTooltipContext<'_>,
    now: u64,
) -> String {
    use super::store::{fabric_surface_display_name, fmt_fabric_remaining};
    use ai_personas::fabric::{PoolHealthState, PoolSurfaceKind};

    let name = fabric_surface_display_name(snap.surface);
    let mut lines = vec![format!(
        "{name} ({}) · {}/{} in-flight",
        snap.surface_slug, snap.active_inflight, snap.envelope.max_concurrent_inflight
    )];
    if let Some(strat) = ctx.routing_strategy {
        lines.push(format!(
            "Routing strategy: {}",
            fmt_routing_strategy_label(strat)
        ));
    }
    if snap.surface == PoolSurfaceKind::GeminiWebTasks {
        if let Some(pair) =
            fmt_browser_tier_preset_pair(ctx.browser_plan_tier, ctx.browser_budget_preset)
        {
            lines.push(format!("Browser ACP profile: {pair}"));
        }
    }
    let mut vel = Vec::new();
    if let Some(rpm) = snap.envelope.max_requests_per_minute {
        vel.push(format!("{}/{rpm} RPM", snap.used_last_minute));
    } else if snap.used_last_minute > 0 {
        vel.push(format!("{} RPM", snap.used_last_minute));
    }
    if snap.surface == PoolSurfaceKind::GeminiWebTasks {
        let (h_used, h_cap, d_used, d_cap) = browser_budget_counts(Some(snap), ctx.browser_budget);
        if h_cap > 0 {
            vel.push(format!("{h_used}/{h_cap} /hr"));
        } else if h_used > 0 {
            vel.push(format!("{h_used} /hr"));
        }
        if d_cap > 0 {
            vel.push(format!("{d_used}/{d_cap} /day"));
        } else if d_used > 0 {
            vel.push(format!("{d_used} /day"));
        }
    } else {
        if let Some(rph) = snap.envelope.max_requests_per_hour {
            vel.push(format!("{}/{rph} /hr", snap.used_last_hour));
        } else if snap.used_last_hour > 0 {
            vel.push(format!("{} /hr", snap.used_last_hour));
        }
        if let Some(rpd) = snap.envelope.max_requests_per_day {
            vel.push(format!("{}/{rpd} /day", snap.used_last_day));
        } else if snap.used_last_day > 0 {
            vel.push(format!("{} /day", snap.used_last_day));
        }
    }
    if !vel.is_empty() {
        lines.push(format!("Velocity: {}", vel.join(" · ")));
    }
    if snap.surface == PoolSurfaceKind::GeminiWebTasks {
        let spacing_secs = ctx
            .browser_budget
            .map(|b| u64::from(b.min_spacing_secs))
            .filter(|&s| s > 0)
            .or_else(|| {
                let s = snap.envelope.min_launch_spacing_ms / 1000;
                (s > 0).then_some(s)
            });
        if let Some(sp) = spacing_secs {
            lines.push(format!("Min spacing: {}", fmt_fabric_remaining(sp)));
        }
        if let Some(b) = ctx.browser_budget {
            if let Some(slot_ts) = b.next_budget_slot_unix.filter(|&ts| ts > now) {
                lines.push(format!(
                    "Next budget slot: in {}",
                    fmt_fabric_remaining(slot_ts.saturating_sub(now))
                ));
            } else if let Some(allow_ts) = b.next_allowed_unix.filter(|&ts| ts > now) {
                lines.push(format!(
                    "Next allowed launch: in {}",
                    fmt_fabric_remaining(allow_ts.saturating_sub(now))
                ));
            }
        }
    }
    if let Some(h) = snap.headroom.filter(|v| v.is_finite()) {
        lines.push(format!(
            "Headroom: {:.0}%",
            (h.clamp(0.0, 1.0) * 100.0).round()
        ));
    }
    if let (Some(rem), Some(tot)) = (snap.remaining_units, snap.total_units) {
        if rem.is_finite() && tot.is_finite() && tot > 0.0 {
            lines.push(format!("Units remaining: {rem:.1}/{tot:.1}"));
        }
    }
    if let Some((total, active)) = ctx.delegated_counts {
        if total > 0 {
            lines.push(format!(
                "Delegated workcells in scope: {total} ({active} active)"
            ));
        }
    }
    if let Some(cb) = &snap.circuit_breaker {
        if cb.requires_manual_reset || cb.reset_at_unix > now {
            let rem = (cb.reset_at_unix > now)
                .then(|| fmt_fabric_remaining(cb.reset_at_unix.saturating_sub(now)));
            let mut b = format!("CIRCUIT BREAKER ({}×): {}", cb.trip_count.max(1), cb.reason);
            if let Some(r) = rem {
                b.push_str(&format!(" · {r} left"));
            }
            if cb.requires_manual_reset {
                b.push_str(" · manual reset required");
            }
            lines.push(b);
        }
    } else {
        match &snap.health {
            PoolHealthState::CircuitOpen {
                reset_at_unix,
                trip_count,
                requires_manual_reset,
                reason,
                ..
            } if *requires_manual_reset || *reset_at_unix > now => {
                let rem = (*reset_at_unix > now)
                    .then(|| fmt_fabric_remaining(reset_at_unix.saturating_sub(now)));
                let mut b = format!("CIRCUIT BREAKER ({}×): {reason}", (*trip_count).max(1));
                if let Some(r) = rem {
                    b.push_str(&format!(" · {r} left"));
                }
                if *requires_manual_reset {
                    b.push_str(" · manual reset required");
                }
                lines.push(b);
            }
            PoolHealthState::Cooldown {
                reset_at_unix,
                reason,
            } if *reset_at_unix > now => {
                let r = fmt_fabric_remaining(reset_at_unix.saturating_sub(now));
                lines.push(format!("COOLDOWN ({r}): {reason}"));
            }
            PoolHealthState::RateLimited { retry_after_unix } if *retry_after_unix > now => {
                let r = fmt_fabric_remaining(retry_after_unix.saturating_sub(now));
                lines.push(format!("RATE LIMITED ({r} remaining)"));
            }
            PoolHealthState::Exhausted { reset_at_unix } if *reset_at_unix > now => {
                let r = fmt_fabric_remaining(reset_at_unix.saturating_sub(now));
                lines.push(format!("EXHAUSTED ({r} until reset)"));
            }
            PoolHealthState::Disconnected { reason, .. } => {
                lines.push(format!("OFFLINE: {reason}"));
            }
            PoolHealthState::Unauthenticated => {
                lines.push("UNAUTHENTICATED: sign in required".to_owned());
            }
            _ => {}
        }
    }
    lines.join("\n")
}

/// Append compact classic `badge()` safety & quota pills (`inflight/cap`, `RPM`, `headroom%`,
/// `COOLDOWN`, `BREAKER`) inside an existing horizontal row.
pub(super) fn paint_surface_safety_badges(
    ui: &mut Ui,
    snap: &ai_personas::fabric::SurfaceSafetySnapshot,
    ctx: &FabricTooltipContext<'_>,
    p: theme::Palette,
) {
    use super::store::fmt_fabric_remaining;
    use ai_personas::fabric::{PoolHealthState, PoolSurfaceKind};

    let now = now_unix();
    let tip = surface_safety_tooltip(snap, ctx, now);

    // 1. In-flight / concurrency cap
    let cap = snap.envelope.max_concurrent_inflight;
    let slot_tone = if snap.active_inflight >= cap && cap > 0 {
        p.amber
    } else if snap.active_inflight > 0 {
        p.teal
    } else {
        p.muted
    };
    badge(ui, &format!("{}/{cap}", snap.active_inflight), slot_tone, p).on_hover_text(&tip);

    // 2. Velocity (hourly + daily budget for Browser ACP; RPM for other surfaces)
    if snap.surface == PoolSurfaceKind::GeminiWebTasks {
        let (h_used, h_cap, d_used, d_cap) = browser_budget_counts(Some(snap), ctx.browser_budget);
        let budget_lbl = match (h_cap > 0, d_cap > 0) {
            (true, true) => Some(format!("{h_used}/{h_cap}h · {d_used}/{d_cap}d")),
            (true, false) => Some(format!("{h_used}/{h_cap}h")),
            (false, true) => Some(format!("{d_used}/{d_cap}d")),
            (false, false) => None,
        };
        if let Some(lbl) = budget_lbl {
            let is_healthy = snap.health.is_routable_at(now);
            let at_cap = (h_cap > 0 && h_used >= h_cap) || (d_cap > 0 && d_used >= d_cap);
            let near_cap = (h_cap > 0 && h_used.saturating_mul(5) >= h_cap.saturating_mul(4))
                || (d_cap > 0 && d_used.saturating_mul(5) >= d_cap.saturating_mul(4));
            let tone = if at_cap {
                if is_healthy { p.amber } else { p.coral }
            } else if near_cap {
                p.amber
            } else if h_used > 0 || d_used > 0 {
                p.teal
            } else {
                p.muted
            };
            badge(ui, &lbl, tone, p).on_hover_text(&tip);
        }
        if let Some(pair) =
            fmt_browser_tier_preset_pair(ctx.browser_plan_tier, ctx.browser_budget_preset)
        {
            badge(ui, &pair, p.purple, p).on_hover_text(&tip);
        }
    } else {
        let is_healthy = snap.health.is_routable_at(now);
        if let Some(rpm) = snap.envelope.max_requests_per_minute.filter(|&v| v > 0) {
            let tone = if snap.used_last_minute >= rpm {
                if is_healthy { p.amber } else { p.coral }
            } else if snap.used_last_minute.saturating_mul(5) >= rpm.saturating_mul(4) {
                p.amber
            } else {
                p.muted
            };
            badge(ui, &format!("{}/{rpm} RPM", snap.used_last_minute), tone, p).on_hover_text(&tip);
        }
        if let Some(rph) = snap.envelope.max_requests_per_hour.filter(|&v| v > 0) {
            let tone = if snap.used_last_hour >= rph {
                if is_healthy { p.amber } else { p.coral }
            } else if snap.used_last_hour.saturating_mul(5) >= rph.saturating_mul(4) {
                p.amber
            } else if snap.used_last_hour > 0 {
                p.teal
            } else {
                p.muted
            };
            badge(ui, &format!("{}/{rph}h", snap.used_last_hour), tone, p).on_hover_text(&tip);
        }
    }

    // 3. Live quota headroom %
    if let Some(h) = snap.headroom.filter(|v| v.is_finite()) {
        let pct = (h.clamp(0.0, 1.0) * 100.0).round();
        let h_tone = if pct >= 50.0 {
            p.teal
        } else if pct >= 20.0 {
            p.amber
        } else {
            p.coral
        };
        badge(ui, &format!("{pct:.0}%"), h_tone, p).on_hover_text(&tip);
    }

    // 4. Breaker / Cooldown / Health alert pill
    let active_cb = snap
        .circuit_breaker
        .as_ref()
        .filter(|cb| cb.requires_manual_reset || cb.reset_at_unix > now);
    if let Some(cb) = active_cb {
        let lbl = if cb.reset_at_unix > now {
            format!(
                "BREAKER · {}",
                fmt_fabric_remaining(cb.reset_at_unix.saturating_sub(now))
            )
        } else {
            "BREAKER".to_owned()
        };
        badge(ui, &lbl, p.coral, p).on_hover_text(&tip);
    } else {
        match &snap.health {
            PoolHealthState::CircuitOpen {
                reset_at_unix,
                requires_manual_reset,
                ..
            } if *requires_manual_reset || *reset_at_unix > now => {
                let lbl = if *reset_at_unix > now {
                    format!(
                        "BREAKER · {}",
                        fmt_fabric_remaining(reset_at_unix.saturating_sub(now))
                    )
                } else {
                    "BREAKER".to_owned()
                };
                badge(ui, &lbl, p.coral, p).on_hover_text(&tip);
            }
            PoolHealthState::Exhausted { reset_at_unix } if *reset_at_unix > now => {
                badge(
                    ui,
                    &format!(
                        "EXHAUSTED · {}",
                        fmt_fabric_remaining(reset_at_unix.saturating_sub(now))
                    ),
                    p.coral,
                    p,
                )
                .on_hover_text(&tip);
            }
            PoolHealthState::Cooldown { reset_at_unix, .. } if *reset_at_unix > now => {
                badge(
                    ui,
                    &format!(
                        "COOLDOWN {}",
                        fmt_fabric_remaining(reset_at_unix.saturating_sub(now))
                    ),
                    p.amber,
                    p,
                )
                .on_hover_text(&tip);
            }
            PoolHealthState::RateLimited { retry_after_unix } if *retry_after_unix > now => {
                badge(
                    ui,
                    &format!(
                        "COOLDOWN {}",
                        fmt_fabric_remaining(retry_after_unix.saturating_sub(now))
                    ),
                    p.amber,
                    p,
                )
                .on_hover_text(&tip);
            }
            PoolHealthState::Unauthenticated => {
                badge(ui, "UNAUTH", p.coral, p).on_hover_text(&tip);
            }
            PoolHealthState::Disconnected { .. } => {
                badge(ui, "OFFLINE", p.amber, p).on_hover_text(&tip);
            }
            _ => {}
        }
    }
}

fn time_window_short_label(w: TimeWindow) -> &'static str {
    match w {
        TimeWindow::Today => "24h",
        TimeWindow::Days7 => "7d",
        TimeWindow::Days30 => "30d",
        TimeWindow::AllTime => "All",
    }
}

fn filter_dismiss_chip(
    ui: &mut Ui,
    label: &str,
    tone: Color32,
    hover_text: &str,
    p: theme::Palette,
) -> bool {
    let chip_fill = p
        .panel
        .lerp_to_gamma(tone, if p.dark { 0.24 } else { 0.14 });
    let chip_ink = p.ink_on(tone, chip_fill);
    ui.add(
        egui::Button::new(
            RichText::new(label)
                .monospace()
                .size(11.0)
                .color(chip_ink),
        )
        .fill(chip_fill)
        .stroke(Stroke::new(0.85_f32, p.border_for(tone)))
        .corner_radius(CornerRadius::same(7)),
    )
    .on_hover_cursor(egui::CursorIcon::PointingHand)
    .on_hover_text(hover_text)
    .clicked()
}

fn show_unified_context_strip(
    ui: &mut Ui,
    ctrl: &mut TrackerController,
    rollup: Option<&TrackerRollup>,
    p: theme::Palette,
) {
    let avail_w = ui.available_width();
    let render_scope_controls = |ui: &mut Ui, ctrl: &mut TrackerController| {
        if let Some(cur_ws) = ctrl.current_workspace().map(PathBuf::from) {
            let is_task = matches!(ctrl.scope, TrackerScope::Task { .. });
            let is_ws = matches!(ctrl.scope, TrackerScope::Workspace(_));
            let is_global = matches!(ctrl.scope, TrackerScope::Global);

            if scope_chip(ui, "This task", is_task, p) && !is_task {
                let wid = ctrl
                    .current_work()
                    .map(ToOwned::to_owned)
                    .or_else(|| {
                        ctrl.workspaces
                            .iter()
                            .find(|w| w.dir == cur_ws)
                            .and_then(|w| w.works.keys().next().cloned())
                    })
                    .unwrap_or_default();
                ctrl.scope = TrackerScope::Task {
                    workspace: cur_ws.clone(),
                    work_id: wid,
                };
                ctrl.recompute();
            }
            ui.label(
                RichText::new("·")
                    .size(11.0)
                    .color(p.muted_subtle()),
            );
            if scope_chip(ui, "Workspace", is_ws, p) && !is_ws {
                ctrl.scope = TrackerScope::Workspace(cur_ws.clone());
                ctrl.recompute();
            }
            ui.label(
                RichText::new("·")
                    .size(11.0)
                    .color(p.muted_subtle()),
            );
            let global_lbl = format!("Global ({})", ctrl.workspaces.len().max(1));
            if scope_chip(ui, &global_lbl, is_global, p) && !is_global {
                ctrl.scope = TrackerScope::Global;
                ctrl.recompute();
            }

            if let TrackerScope::Task {
                workspace: ref ws_dir,
                work_id: ref mut selected_wid,
            } = ctrl.scope
            {
                if let Some(ws) = ctrl.workspaces.iter().find(|w| &w.dir == ws_dir) {
                    if ws.works.len() > 1 {
                        ui.add_space(4.0);
                        let current_label = ws
                            .works
                            .get(selected_wid)
                            .map(|w| clip_str(&w.title, 28))
                            .unwrap_or_else(|| "Select task".to_owned());
                        let mut next_wid = None;
                        egui::ComboBox::from_id_salt("llm-tracker-task-picker")
                            .selected_text(RichText::new(current_label).size(11.0))
                            .width(190.0)
                            .show_ui(ui, |ui| {
                                for (wid, meta) in &ws.works {
                                    if ui
                                        .selectable_label(
                                            wid == selected_wid,
                                            clip_str(&meta.title, 44),
                                        )
                                        .clicked()
                                    {
                                        next_wid = Some(wid.clone());
                                    }
                                }
                            });
                        if let Some(wid) = next_wid {
                            *selected_wid = wid;
                            ctrl.recompute();
                        }
                    }
                }
            }
        } else {
            let ws_n = ctrl.workspaces.len();
            ui.label(design::caption(
                &format!(
                    "GLOBAL · {ws_n} {}",
                    plural(ws_n as u64, "WORKSPACE", "WORKSPACES")
                ),
                p.ink_on(p.accent, p.canvas),
            ));
        }

        if let Some(r) = rollup {
            if let Some(fa) = ctrl.filter_account.clone() {
                ui.add_space(4.0);
                let label = r
                    .accounts
                    .iter()
                    .find(|a| a.account_key == fa)
                    .map(|a| a.display_name.clone())
                    .unwrap_or(fa);
                if filter_dismiss_chip(
                    ui,
                    &format!("Account: {} ×", clip_str(&label, 24)),
                    p.purple,
                    "Click to clear account filter",
                    p,
                ) {
                    ctrl.filter_account = None;
                    ctrl.recompute();
                }
            }
            if let Some(day_u) = ctrl.filter_day_utc {
                ui.add_space(4.0);
                if filter_dismiss_chip(
                    ui,
                    &format!("Day: {} ×", fmt_utc_date(day_u)),
                    p.teal,
                    "Click to clear calendar day filter",
                    p,
                ) {
                    ctrl.filter_day_utc = None;
                    ctrl.recompute();
                }
            }
        }
    };

    let render_window_controls = |ui: &mut Ui, ctrl: &mut TrackerController, rtl: bool| {
        let len = TimeWindow::ALL.len();
        for idx in 0..len {
            let w = TimeWindow::ALL[if rtl { len - 1 - idx } else { idx }];
            if idx > 0 {
                ui.label(
                    RichText::new("·")
                        .size(11.0)
                        .color(p.muted_subtle()),
                );
            }
            if scope_chip(ui, time_window_short_label(w), ctrl.window == w, p) && ctrl.window != w {
                ctrl.window = w;
                ctrl.filter_day_utc = None;
                ctrl.recompute();
            }
        }
    };

    let has_extra_filters = ctrl.filter_account.is_some()
        || ctrl.filter_day_utc.is_some()
        || matches!(ctrl.scope, TrackerScope::Task { .. });
    if avail_w >= 820.0 || (avail_w >= 540.0 && !has_extra_filters) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
            render_scope_controls(ui, ctrl);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                render_window_controls(ui, ctrl, true);
                let show_span = if has_extra_filters {
                    avail_w >= 1100.0
                } else {
                    avail_w >= 860.0
                };
                if show_span {
                    if let Some(r) = rollup {
                        let now = now_unix();
                        let span = fmt_span(r.first_call_unix, r.last_call_unix);
                        let last_age = if r.last_call_unix > 0 {
                            format!(" · last {}", fmt_relative_age(r.last_call_unix, now))
                        } else {
                            String::new()
                        };
                        let accts_n = r.accounts.len();
                        let tasks_n = r.tasks.len();
                        ui.add_space(10.0);
                        ui.label(
                            RichText::new(format!("{span}{last_age}"))
                                .monospace()
                                .size(11.0)
                                .color(p.muted),
                        )
                        .on_hover_ui(|ui| {
                            ui.label(format!(
                                "{span}{last_age}\n{} compute · {accts_n} {} · {tasks_n} {}",
                                fmt_hours_human(r.active_runtime_hours),
                                if accts_n == 1 { "account" } else { "accounts" },
                                if tasks_n == 1 { "task" } else { "tasks" },
                            ));
                        });
                    }
                }
            });
        });
    } else {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(4.0, 4.0);
            render_scope_controls(ui, ctrl);
            ui.add_space(10.0);
            render_window_controls(ui, ctrl, false);
        });
    }
    ui.add_space(4.0);
    design::divider_h(ui);
}

fn scope_chip(ui: &mut Ui, label: &str, selected: bool, p: theme::Palette) -> bool {
    let font = FontId::new(
        11.5,
        if selected {
            theme::font_semibold()
        } else {
            theme::font_medium()
        },
    );
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font, Color32::PLACEHOLDER);
    let size = vec2((galley.size().x + 12.0).ceil(), 24.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::WidgetType::SelectableLabel,
            ui.is_enabled(),
            selected,
            label,
        )
    });
    if resp.hovered() {
        ui.painter().rect_filled(
            rect,
            CornerRadius::same(5),
            p.hover.gamma_multiply(0.55),
        );
    }
    let text_col = if selected || resp.hovered() {
        p.text
    } else {
        p.muted
    };
    ui.painter().galley(
        pos2(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5 - 0.5,
        ),
        galley,
        text_col,
    );
    if selected {
        let inset = 4.0_f32;
        ui.painter().line_segment(
            [
                pos2(rect.left() + inset, rect.bottom() - 1.5),
                pos2(rect.right() - inset, rect.bottom() - 1.5),
            ],
            Stroke::new(2.0_f32, p.accent),
        );
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}
