//! Tab 1: Observatory layout (Quota Strip, Radial Instrument Cluster, Charts, Billing Mix).

use super::{
    charts::{
        paint_cache_arc_dial_instrument, show_daily_and_timeline_card,
        show_latency_histogram_card, show_persona_constellation_card, show_sankey_flow_ribbon_card,
    },
    compact_tokens,
    fmt::{
        badge, billed_spend_tag, billing_color, clip_str, colab_cu_balance_tone,
        colab_live_status_badge, fmt_billed_usd, fmt_market_equiv_usd, fmt_raw_bytes_summary,
        fmt_tokens_with_unknown, format_call_subcounts, frameless_link, legend_dot, plural,
        responsive_two_col, show_instrument_card, show_section_card, HERO_CARD_INNER_MIN_H,
    },
    fmt_duration_ms, fmt_hours_human, fmt_int, fmt_usd, fmt_usd_short,
};
use super::super::{
    pricing::BillingMode,
    store::{fmt_utc_datetime, MetricBucket, QuotaAlert, TrackerRollup, TrackerScope},
    TrackerAction, TrackerController, TrackerTab,
};
use crate::desktop::{design, theme};
use eframe::egui::{
    self, pos2, vec2, Align, CornerRadius, Layout, Rect, RichText, Sense, Stroke, Ui,
};

pub(super) fn show_observatory_tab(
    ui: &mut Ui,
    ctrl: &mut TrackerController,
    r: &TrackerRollup,
    has_workspace_context: bool,
    p: theme::Palette,
    actions: &mut Vec<TrackerAction>,
) {
    // 1. Live Provider Quota / Account Alert Strip (with clear Free-tier vs Credits vs Colab CU wording!)
    let active_alerts: Vec<_> = r.quota_alerts.iter().filter(|a| a.active_now).collect();
    let show_openrouter_quota = r.openrouter_free.is_some()
        && (matches!(ctrl.scope, TrackerScope::Global)
            || r.accounts
                .iter()
                .any(|a| a.provider_label.to_ascii_lowercase().contains("openrouter")));
    let scope_has_colab_ws = ctrl.workspaces.iter().any(|w| {
        w.is_colab_cli_configured
            && match &ctrl.scope {
                TrackerScope::Global => true,
                TrackerScope::Workspace(dir) => &w.dir == dir,
                TrackerScope::Task { workspace, .. } => &w.dir == workspace,
            }
    });
    let show_colab_quota = r.colab_summary.calls > 0
        || r.accounts
            .iter()
            .any(|a| a.billing_mode == BillingMode::ColabCompute)
        || scope_has_colab_ws
        || (matches!(ctrl.scope, TrackerScope::Global)
            && (r.colab_summary.live_balance_cu.is_some() || ctrl.has_colab_workspace()));
    if !active_alerts.is_empty() || show_openrouter_quota || show_colab_quota {
        let strip_ctx = QuotaStripCtx {
            ctrl,
            rollup: r,
            active_alerts: &active_alerts,
            show_openrouter_quota,
            show_colab_quota,
            has_workspace_context,
        };
        show_quota_strip(ui, &strip_ctx, p, actions);
        ui.add_space(10.0);
    }

    // 2. SIGNATURE VISUAL #1: Radial Instrument Cluster (Token Observatory + Vernier 240° Cache Dial + Spend/Value Bridge)
    show_radial_instrument_cluster(ui, r, p);
    ui.add_space(10.0);

    // 3. SIGNATURE VISUAL #2: Interactive 3-Column Sankey Flow Ribbon (`ACCOUNT → MODEL → PURPOSE`)
    show_sankey_flow_ribbon_card(ui, ctrl, &r.flow, p);
    ui.add_space(10.0);

    // 4. SIGNATURE VISUALS #3 & #4: Per-Persona Cost Constellation + Latency & Decode-Speed Histogram
    let has_constellation = !r.personas.is_empty();
    let has_latency = r.latency_hist.sample_count > 0;
    if has_constellation && has_latency {
        responsive_two_col(
            ui,
            840.0,
            |ui| show_persona_constellation_card(ui, ctrl, &r.personas, p),
            |ui| show_latency_histogram_card(ui, &r.latency_hist, p),
        );
        ui.add_space(10.0);
    } else if has_constellation {
        show_persona_constellation_card(ui, ctrl, &r.personas, p);
        ui.add_space(10.0);
    } else if has_latency {
        show_latency_histogram_card(ui, &r.latency_hist, p);
        ui.add_space(10.0);
    }

    // 5. Clickable Daily Calendar Strip + Real-Date Chronological Timeline
    show_daily_and_timeline_card(ui, ctrl, r, p);
    ui.add_space(10.0);

    // 6. Billing Modes & Hosting Controls (Actual-vs-Market already in Hero Instrument #3)
    show_billing_mix_compact_card(ui, ctrl, r, p);
}

struct QuotaStripCtx<'a> {
    ctrl: &'a TrackerController,
    rollup: &'a TrackerRollup,
    active_alerts: &'a [&'a QuotaAlert],
    show_openrouter_quota: bool,
    show_colab_quota: bool,
    has_workspace_context: bool,
}

fn show_quota_strip(
    ui: &mut Ui,
    ctx: &QuotaStripCtx<'_>,
    p: theme::Palette,
    actions: &mut Vec<TrackerAction>,
) {
    let ctrl = ctx.ctrl;
    let r = ctx.rollup;
    let active_alerts = ctx.active_alerts;
    let show_openrouter_quota = ctx.show_openrouter_quota;
    let show_colab_quota = ctx.show_colab_quota;
    let has_workspace_context = ctx.has_workspace_context;
    let has_active = !active_alerts.is_empty();
    let has_true_quota_alert = active_alerts
        .iter()
        .any(|a| !a.is_colab_disconnect && a.http_status != 502);
    let strip_accent = if has_true_quota_alert {
        p.coral
    } else if has_active {
        p.amber
    } else if show_colab_quota && !show_openrouter_quota {
        p.blue
    } else {
        p.teal
    };
    let bg = if has_active {
        p.panel
            .lerp_to_gamma(strip_accent, if p.dark { 0.13 } else { 0.08 })
    } else {
        p.panel
            .lerp_to_gamma(strip_accent, if p.dark { 0.08 } else { 0.05 })
    };
    let border = if has_active {
        strip_accent.gamma_multiply(0.60)
    } else {
        p.border
    };

    let inner = egui::Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(14, 10))
        .shadow(p.shadow())
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            for alert in active_alerts {
                let is_disconnect = alert.is_colab_disconnect || alert.http_status == 502;
                let alert_tone = if is_disconnect { p.amber } else { p.coral };
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let alert_badge = if alert.is_daily_free_limit {
                        format!("DAILY FREE QUOTA HIT · HTTP {}", alert.http_status)
                    } else if alert.is_quota_exhausted {
                        if alert.http_status == 0 {
                            "COLAB QUOTA EXHAUSTED".to_owned()
                        } else {
                            format!("QUOTA EXHAUSTED · HTTP {}", alert.http_status)
                        }
                    } else if is_disconnect {
                        if alert.http_status > 0 {
                            format!("COLAB RUNTIME DISCONNECTED · HTTP {}", alert.http_status)
                        } else {
                            "COLAB RUNTIME DISCONNECTED".to_owned()
                        }
                    } else if alert.http_status == 0 {
                        "COLAB RUNTIME DISCONNECTED".to_owned()
                    } else {
                        format!("RATE LIMITED · HTTP {}", alert.http_status)
                    };
                    badge(ui, &alert_badge, alert_tone, p);
                    let hits_str = if alert.models_count > 1 {
                        format!("{}× across {} models", alert.total_hits, alert.models_count)
                    } else {
                        format!("{}×", alert.total_hits)
                    };
                    ui.label(
                        design::semibold(
                            format!(
                                "{}  ·  {}  ·  on {} ({hits_str})",
                                alert.account_display,
                                alert.model,
                                fmt_utc_datetime(alert.last_seen_unix),
                            ),
                            12.0_f32,
                        )
                        .color(p.text),
                    );
                    if has_workspace_context {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if theme::primary_btn(ui, "Switch provider / model →").clicked() {
                                actions.push(TrackerAction::OpenConnectionSettings);
                            }
                        });
                    }
                });
                ui.add_space(2.0);
                ui.label(
                    RichText::new(format!(
                        "Purpose: {}  —  {}",
                        clip_str(&alert.work_title, 48),
                        clip_str(&alert.message, 140)
                    ))
                    .monospace()
                    .size(11.0)
                    .color(p.ink_on(alert_tone, bg)),
                );
                if let Some(rl) = &alert.rate_limit {
                    ui.add_space(3.0);
                    ui.horizontal_wrapped(|ui| {
                        if let Some(rem) = &rl.remaining_requests {
                            let lim = rl.limit_requests.as_deref().unwrap_or("?");
                            badge(ui, &format!("Reqs left: {rem}/{lim}"), p.amber, p);
                        }
                        if let Some(rem) = &rl.remaining_tokens {
                            let lim = rl.limit_tokens.as_deref().unwrap_or("?");
                            badge(ui, &format!("Toks left: {rem}/{lim}"), p.amber, p);
                        }
                        if let Some(ra) = &rl.retry_after {
                            badge(ui, &format!("Retry-After: {ra}"), p.coral, p);
                        }
                        if let Some(rs) = &rl.reset_requests {
                            badge(ui, &format!("Reset: {rs}"), p.muted, p);
                        }
                    });
                }
                ui.add_space(5.0);
            }

            if let Some(or) = show_openrouter_quota
                .then_some(r.openrouter_free.as_ref())
                .flatten()
            {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let hit = or.daily_limit_hit_today || or.requests_today_utc >= or.daily_cap;
                    let ratio = if or.daily_cap > 0 {
                        (or.requests_today_utc as f32 / or.daily_cap as f32).clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let bar_tone = if hit {
                        p.coral
                    } else if ratio >= 0.80 {
                        p.amber
                    } else {
                        p.green
                    };
                    let key_tag = or
                        .key_quota
                        .as_ref()
                        .and_then(|k| k.label.as_deref())
                        .map(|l| format!("OpenRouter ({l})"))
                        .unwrap_or_else(|| "OpenRouter".to_owned());
                    ui.label(
                        design::semibold(format!("{key_tag} · Today UTC"), 11.5_f32).color(p.text),
                    );
                    let display_reqs = if hit && or.requests_today_utc > or.daily_cap {
                        format!(
                            "{0}+ / {0} free reqs · EXHAUSTED (resets 00:00 UTC)",
                            or.daily_cap
                        )
                    } else if hit && or.requests_today_utc < or.daily_cap {
                        format!(
                            "{0} / {0} daily cap EXHAUSTED ({1} logged here · resets 00:00 UTC)",
                            or.daily_cap, or.requests_today_utc
                        )
                    } else if hit {
                        format!(
                            "{0} / {0} free reqs · EXHAUSTED (resets 00:00 UTC)",
                            or.daily_cap
                        )
                    } else {
                        format!(
                            "{} / {} free reqs used today",
                            or.requests_today_utc, or.daily_cap
                        )
                    };
                    badge(ui, &display_reqs, bar_tone, p);

                    if let Some(kq) = &or.key_quota {
                        if kq.is_free_tier {
                            let cap_note = kq
                                .limit_usd
                                .map(|lim| {
                                    format!(
                                        "Free tier ($0 credits · {} key spend cap)",
                                        fmt_usd_short(lim)
                                    )
                                })
                                .unwrap_or_else(|| "Free tier ($0 deposited credits)".to_owned());
                            badge(ui, &cap_note, p.amber, p).on_hover_text(
                                "OpenRouter free-tier accounts have $0 deposited credits (50 free-model requests/day). Any key limit shown is a safety spend cap, not cash credit.",
                            );
                        } else {
                            if let Some(rem) = kq.limit_remaining_usd {
                                badge(ui, &format!("Credits left: {}", fmt_usd(rem)), p.teal, p);
                            }
                            if kq.usage_usd > 0.0 {
                                badge(
                                    ui,
                                    &format!(
                                        "Billed: {} ({} today)",
                                        fmt_usd(kq.usage_usd),
                                        fmt_usd(kq.usage_daily_usd)
                                    ),
                                    p.muted,
                                    p,
                                );
                            }
                        }
                    }
                    if or.all_key_quotas.len() > 1 {
                        badge(
                            ui,
                            &format!("{} OpenRouter keys tracked", or.all_key_quotas.len()),
                            p.muted,
                            p,
                        );
                    }
                });
                ui.add_space(4.0);
                let bar_w = ui.available_width().max(60.0);
                let (rect, _) = ui.allocate_exact_size(vec2(bar_w, 6.0), Sense::hover());
                let fill_ratio = if or.daily_limit_hit_today {
                    1.0
                } else if or.daily_cap > 0 {
                    (or.requests_today_utc as f32 / or.daily_cap as f32).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                let bar_tone = if or.daily_limit_hit_today || fill_ratio >= 0.99 {
                    p.coral
                } else if fill_ratio >= 0.80 {
                    p.amber
                } else {
                    p.green
                };
                ui.painter()
                    .rect_filled(rect, CornerRadius::same(3), p.plinth);
                if fill_ratio > 0.0 {
                    ui.painter().rect_filled(
                        Rect::from_min_size(
                            rect.min,
                            vec2(rect.width() * fill_ratio, rect.height()),
                        ),
                        CornerRadius::same(3),
                        bar_tone,
                    );
                }
            }

            if show_colab_quota {
                if show_openrouter_quota {
                    ui.add_space(8.0);
                }
                let colab = &r.colab_summary;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    badge(ui, BillingMode::ColabCompute.short_badge(), p.blue, p);
                    let acct_hdr = match &colab.live_account_email {
                        Some(email) => format!("Google Colab ({email})"),
                        None => "Google Colab CLI".to_owned(),
                    };
                    ui.label(design::semibold(acct_hdr, 11.5_f32).color(p.text));
                    if let Some(plan_lbl) = &colab.plan_label {
                        if !plan_lbl.eq_ignore_ascii_case("google colab cli") {
                            badge(ui, plan_lbl, p.purple, p);
                        }
                    }
                    let colab_is_free = colab.plan_monthly_usd.is_some_and(|m| m <= 0.0);
                    if let Some(bal) = colab.live_balance_cu {
                        let tone = colab_cu_balance_tone(bal, colab_is_free, p);
                        let bal_txt = match colab.included_monthly_cu.filter(|&v| v > 0.0) {
                            Some(inc) => format!("{bal:.1} / {inc:.0} CU left"),
                            None => format!("{bal:.1} CU balance"),
                        };
                        badge(ui, &bal_txt, tone, p);
                    } else if let Some(live) = &ctrl.colab_live {
                        let (lbl, tone) = colab_live_status_badge(live, p);
                        badge(ui, lbl, tone, p).on_hover_text(&live.status_summary);
                    } else {
                        badge(ui, "Plan: Retrieving live from Google Colab CLI…", p.amber, p);
                    }
                    if let Some(rate) = colab.live_consumption_rate_hourly.filter(|&v| v > 0.0) {
                        badge(ui, &format!("{rate:.2} CU/hr burn"), p.teal, p);
                    }
                    if let Some(active) = colab.live_active_assignments.filter(|&n| n > 0) {
                        badge(
                            ui,
                            &format!(
                                "{active} active runtime{}",
                                if active == 1 { "" } else { "s" }
                            ),
                            p.green,
                            p,
                        );
                    }
                    if colab.estimated_cu_burned > 0.005 {
                        badge(
                            ui,
                            &format!("~{:.2} CU used in scope", colab.estimated_cu_burned),
                            p.muted,
                            p,
                        );
                    }
                });

                if let Some(bal) = colab.live_balance_cu {
                    ui.add_space(4.0);
                    let denom = colab
                        .included_monthly_cu
                        .filter(|&v| v > 0.0)
                        .unwrap_or_else(|| if bal > 100.0 { 500.0 } else { 100.0 })
                        .max(bal)
                        .max(1.0);
                    let colab_is_free = colab.plan_monthly_usd.is_some_and(|m| m <= 0.0);
                    let rem_ratio = (bal / denom).clamp(0.0, 1.0) as f32;
                    let bar_tone = if colab_is_free {
                        if bal > 0.0 {
                            p.blue
                        } else {
                            p.muted
                        }
                    } else if bal <= 2.0 || rem_ratio <= 0.05 {
                        p.coral
                    } else if bal <= 15.0 || rem_ratio <= 0.20 {
                        p.amber
                    } else {
                        p.blue
                    };
                    let bar_w = ui.available_width().max(60.0);
                    let (rect, resp) = ui.allocate_exact_size(vec2(bar_w, 6.0), Sense::hover());
                    ui.painter()
                        .rect_filled(rect, CornerRadius::same(3), p.plinth);
                    if rem_ratio > 0.0 {
                        ui.painter().rect_filled(
                            Rect::from_min_size(
                                rect.min,
                                vec2((rect.width() * rem_ratio).max(3.0), rect.height()),
                            ),
                            CornerRadius::same(3),
                            bar_tone,
                        );
                    }
                    resp.on_hover_ui(|ui| {
                        let eta_line = colab
                            .live_consumption_rate_hourly
                            .filter(|&rate| rate > 0.001)
                            .map(|rate| {
                                format!("\nEst. remaining runtime at current burn: {:.1}h", bal / rate)
                            })
                            .unwrap_or_default();
                        let probed_line = colab
                            .live_probed_unix
                            .map(|ts| format!("\nLast probed: {}", fmt_utc_datetime(ts)))
                            .unwrap_or_default();
                        ui.label(format!(
                            "Google Colab Compute Units balance: {bal:.2} CU (scale {denom:.0} CU){eta_line}\nScope usage: ~{:.2} CU across {} {}{probed_line}",
                            colab.estimated_cu_burned,
                            fmt_int(colab.calls),
                            plural(colab.calls, "call", "calls"),
                        ));
                    });
                }
            }
        });
    let _ = inner;
}

// ───────────────────────────── SIGNATURE VISUAL #1: Radial Instrument Cluster ─────────────────────────────

fn show_radial_instrument_cluster(ui: &mut Ui, r: &TrackerRollup, p: theme::Palette) {
    let t = &r.total;
    let avail = ui.available_width();

    if avail >= 920.0 {
        ui.columns(3, |cols| {
            paint_token_observatory_instrument(&mut cols[0], t, r, p);
            paint_cache_arc_dial_instrument(&mut cols[1], t, p);
            paint_spend_value_bridge_instrument(&mut cols[2], r, p);
        });
    } else if avail >= 580.0 {
        paint_token_observatory_instrument(ui, t, r, p);
        ui.add_space(8.0);
        ui.columns(2, |cols| {
            paint_cache_arc_dial_instrument(&mut cols[0], t, p);
            paint_spend_value_bridge_instrument(&mut cols[1], r, p);
        });
    } else {
        paint_token_observatory_instrument(ui, t, r, p);
        ui.add_space(8.0);
        paint_cache_arc_dial_instrument(ui, t, p);
        ui.add_space(8.0);
        paint_spend_value_bridge_instrument(ui, r, p);
    }
}

fn paint_token_observatory_instrument(
    ui: &mut Ui,
    t: &MetricBucket,
    r: &TrackerRollup,
    p: theme::Palette,
) {
    show_instrument_card(ui, p, Some(p.teal), |ui| {
        ui.set_min_height(HERO_CARD_INNER_MIN_H);
        ui.horizontal(|ui| {
            ui.label(design::caption("TOKEN VOLUME", p.muted));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let lat = t
                    .avg_latency_ms()
                    .map(fmt_duration_ms)
                    .unwrap_or_else(|| "—".into());
                ui.label(
                    RichText::new(format!(
                        "{} {} · avg {lat}",
                        fmt_int(t.calls),
                        plural(t.calls, "call", "calls")
                    ))
                    .monospace()
                    .size(11.0)
                    .color(p.muted),
                );
            });
        });
        ui.add_space(2.0);
        let tok_headline = fmt_tokens_with_unknown(t.total_tokens, t.unreported_token_calls);
        let tok_headline_col = if t.has_unknown_tokens() && t.total_tokens == 0 {
            p.ink_on(p.amber, p.panel)
        } else {
            p.text
        };
        ui.horizontal(|ui| {
            ui.label(design::semibold(tok_headline, 26.0_f32).color(tok_headline_col));
            ui.add_space(6.0);
            ui.vertical(|ui| {
                ui.add_space(1.0);
                ui.label(
                    RichText::new(format!(
                        "{} prompt · {} reply",
                        compact_tokens(t.input_tokens),
                        compact_tokens(t.output_tokens)
                    ))
                    .size(11.0)
                    .color(p.muted),
                );
                ui.label(
                    RichText::new(format!(
                        "{} thinking · {} active",
                        compact_tokens(t.reasoning_tokens),
                        fmt_hours_human(r.active_runtime_hours)
                    ))
                    .size(11.0)
                    .color(p.ink_on(p.purple, p.panel)),
                );
            });
        });
        if let Some(raw_bytes) = fmt_raw_bytes_summary(t) {
            ui.add(
                egui::Label::new(
                    RichText::new(format!("Raw bytes: {raw_bytes}"))
                        .monospace()
                        .size(10.5)
                        .color(p.muted),
                )
                .truncate(),
            )
            .on_hover_text(format!("Raw bytes observed: {raw_bytes}"));
        }
        ui.add_space(4.0);

        // Micro stacked token bar with crisp 1px segment gaps
        let segs = [
            ("Fresh prompt", t.fresh_input_tokens(), p.teal),
            ("Cached prompt", t.cached_input_tokens, p.green),
            ("Cache write", t.cache_write_tokens, p.blue),
            ("Direct reply", t.direct_output_tokens(), p.amber),
            ("Thinking", t.reasoning_tokens, p.purple),
        ];
        let sum: u64 = segs.iter().map(|s| s.1).sum();
        let bw = ui.available_width().max(60.0);
        let (rect, resp) = ui.allocate_exact_size(vec2(bw, 8.0), Sense::hover());
        ui.painter()
            .rect_filled(rect, CornerRadius::same(4), p.plinth);
        if sum > 0 {
            let active: Vec<(&str, u64, egui::Color32)> =
                segs.into_iter().filter(|s| s.1 > 0).collect();
            let gap = 1.0_f32;
            let total_gap = gap * active.len().saturating_sub(1) as f32;
            let usable = (rect.width() - total_gap).max(1.0);
            let min_w = 2.0_f32.min(usable / active.len().max(1) as f32);
            let raw: Vec<f32> = active
                .iter()
                .map(|&(_, val, _)| ((val as f64 / sum as f64) as f32 * usable).max(min_w))
                .collect();
            let raw_sum: f32 = raw.iter().sum();
            let scale = if raw_sum > 0.0 { usable / raw_sum } else { 0.0 };
            let mut x = rect.left();
            let last_idx = active.len().saturating_sub(1);
            for (idx, (&(_, _, col), &rw)) in active.iter().zip(&raw).enumerate() {
                let ex = if idx == last_idx {
                    rect.right()
                } else {
                    (x + (rw * scale).max(1.0)).min(rect.right())
                };
                if ex > x {
                    ui.painter().rect_filled(
                        Rect::from_min_max(pos2(x, rect.top()), pos2(ex, rect.bottom())),
                        CornerRadius::same(2),
                        col,
                    );
                }
                x = (ex + gap).min(rect.right());
            }
            resp.on_hover_ui(|ui| {
                for &(l, v, _) in &active {
                    ui.label(
                        RichText::new(format!(
                            "{l}: {} ({:.1}%)",
                            fmt_int(v),
                            v as f64 / sum as f64 * 100.0
                        ))
                        .monospace()
                        .size(11.0),
                    );
                }
            });
        }

        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 2.0);
            legend_dot(ui, "Fresh", p.teal, p);
            legend_dot(ui, "Cached", p.green, p);
            if t.cache_write_tokens > 0 {
                legend_dot(ui, "Write", p.blue, p);
            }
            legend_dot(ui, "Reply", p.amber, p);
            legend_dot(ui, "Thinking", p.purple, p);
        });

        ui.add_space(4.0);
        let sub_counts = format_call_subcounts(t, false);
        ui.add(
            egui::Label::new(RichText::new(&sub_counts).size(11.0).color(p.muted)).truncate(),
        )
        .on_hover_text(&sub_counts);
    });
}

fn paint_spend_value_bridge_instrument(ui: &mut Ui, r: &TrackerRollup, p: theme::Palette) {
    let t = &r.total;
    let cs = &r.cloud_summary;
    let has_deployed_cloud = !cs.instances.is_empty() && cs.total_instance_cost_usd > 0.0;
    let colab = &r.colab_summary;
    let colab_is_free = colab.plan_monthly_usd.is_some_and(|m| m <= 0.0);
    let colab_zero_api = t.actual_billed_usd <= 1e-9
        && !t.has_unknown_cost()
        && (colab.calls > 0 || r.by_billing.contains_key(&BillingMode::ColabCompute));
    let colab_cu_billed = colab_zero_api
        && t.measured_cost_calls == 0
        && r.subscription_roi.is_empty()
        && !has_deployed_cloud
        && colab.estimated_cu_burned > 0.005;

    let (pill_text, pill_tone, footer_text, footer_hover) = if let Some(sub) =
        r.subscription_roi.first()
    {
        let m_str = sub
            .value_multiplier
            .map(|m| format!("{m:.1}× ON {}/MO", fmt_usd_short(sub.monthly_usd)))
            .unwrap_or_else(|| "OAUTH PLAN".to_owned());
        let cloud_note = if has_deployed_cloud {
            format!(
                " · Cloud {} ({} net cash)",
                fmt_usd(cs.total_instance_cost_usd),
                fmt_usd(cs.total_net_cash_usd)
            )
        } else {
            String::new()
        };
        let foot = format!(
            "{} API value on {} ({}/mo){cloud_note}",
            fmt_usd(sub.market_equiv_usd),
            sub.account_display,
            fmt_usd_short(sub.monthly_usd)
        );
        (m_str, p.purple, foot.clone(), foot)
    } else if has_deployed_cloud {
        let net_txt = format!("CLOUD NET {}", fmt_usd(cs.total_net_cash_usd));
        let foot = format!(
            "Cloud {} · {} credits used ({} left)",
            fmt_usd(cs.total_instance_cost_usd),
            fmt_usd(cs.total_credits_used_usd),
            fmt_usd(cs.total_credits_remaining_usd),
        );
        (
            net_txt,
            if cs.total_net_cash_usd <= 0.001 {
                p.green
            } else {
                p.blue
            },
            foot.clone(),
            foot,
        )
    } else if colab.calls > 0 {
        let colab_unreported_tok = r
            .by_billing
            .get(&BillingMode::ColabCompute)
            .map_or(0, |b| b.unreported_token_calls);
        let colab_api_equiv = fmt_market_equiv_usd(
            colab.hypothetical_api_usd,
            colab.total_tokens,
            colab_unreported_tok,
        );
        let pill = if let Some(bal) = colab.live_balance_cu {
            format!("COLAB {bal:.1} CU LEFT")
        } else {
            format!("COLAB ~{:.2} CU", colab.estimated_cu_burned)
        };
        let (foot, hover) = if colab_is_free {
            (
                format!(
                    "Colab ~{:.2} CU ($0 Free) · {colab_api_equiv} API eq",
                    colab.estimated_cu_burned,
                ),
                format!(
                    "Google Colab Free: ~{:.2} CU ($0.00) · Commercial API equiv {colab_api_equiv}",
                    colab.estimated_cu_burned,
                ),
            )
        } else {
            let bal_note = colab
                .live_balance_cu
                .map(|b| format!(" · {b:.1} CU balance"))
                .unwrap_or_default();
            if colab_unreported_tok > 0 && colab.total_tokens == 0 {
                (
                    format!(
                        "Colab ~{:.2} CU (~{}) · API equiv unknown",
                        colab.estimated_cu_burned,
                        fmt_usd(colab.estimated_cu_cost_usd),
                    ),
                    format!(
                        "Colab ~{:.2} CU (~{}){bal_note} → commercial API equiv {colab_api_equiv}",
                        colab.estimated_cu_burned,
                        fmt_usd(colab.estimated_cu_cost_usd),
                    ),
                )
            } else {
                let delta = colab.hypothetical_api_usd - colab.estimated_cu_cost_usd;
                let sign = if delta >= 0.0 { "+" } else { "" };
                (
                    format!(
                        "Colab ~{:.2} CU (~{}) · {sign}{} vs API",
                        colab.estimated_cu_burned,
                        fmt_usd(colab.estimated_cu_cost_usd),
                        fmt_usd(delta),
                    ),
                    format!(
                        "Colab ~{:.2} CU (~{}){bal_note} → {colab_api_equiv} commercial API equiv ({sign}{} vs API)",
                        colab.estimated_cu_burned,
                        fmt_usd(colab.estimated_cu_cost_usd),
                        fmt_usd(delta),
                    ),
                )
            }
        };
        (pill, p.blue, foot, hover)
    } else {
        let saved = t.saved_vs_market_usd();
        let verified_plans: Vec<String> = r
            .accounts
            .iter()
            .filter_map(|a| a.verified_plan_label.clone())
            .collect();
        let foot = if t.uncertain_calls > 0 {
            format!(
                "{} uncertain (Lane C) {} — remote provider tokens & cost unknown",
                t.uncertain_calls,
                plural(t.uncertain_calls, "call", "calls"),
            )
        } else if !verified_plans.is_empty() {
            format!("Verified live plans: {}", verified_plans.join(" · "))
        } else if t.total_tokens > 0 {
            format!(
                "Market benchmark: {}/1M tok · {} {}",
                fmt_usd(t.market_equiv_usd * 1e6 / t.total_tokens as f64),
                r.accounts.len(),
                plural(r.accounts.len() as u64, "account", "accounts"),
            )
        } else {
            "No billed or inferred tokens yet".to_owned()
        };
        (
            if t.has_unknown_cost() && !t.has_measured_spend() && !t.has_estimated_spend() {
                "COST UNKNOWN".to_owned()
            } else if t.has_unknown_cost() {
                format!("+{} UNKNOWN", t.unreported_cost_calls)
            } else if saved > 0.0001 {
                format!("SAVED {}", fmt_usd(saved))
            } else if t.has_estimated_spend() && !t.has_measured_spend() {
                "EST. API".to_owned()
            } else if t.has_measured_spend() {
                "MEASURED".to_owned()
            } else {
                "UNREPORTED".to_owned()
            },
            if t.has_unknown_cost() {
                p.amber
            } else if saved > 0.0001 {
                p.green
            } else if t.has_measured_spend() || t.has_estimated_spend() {
                p.amber
            } else {
                p.muted
            },
            foot.clone(),
            foot,
        )
    };

    let provenance_label: String = if colab_cu_billed {
        if colab_is_free {
            "Colab compute ($0 Free)".to_owned()
        } else if let Some(m) = colab.plan_monthly_usd.filter(|&v| v > 0.0) {
            format!("Colab compute ({}/mo plan)", fmt_usd_short(m))
        } else if colab.estimated_cu_cost_usd > 0.0001 {
            format!(
                "Colab compute (~{})",
                fmt_usd_short(colab.estimated_cu_cost_usd),
            )
        } else {
            "Colab compute".to_owned()
        }
    } else if t.has_measured_spend() || t.has_estimated_spend() || t.has_unknown_cost() {
        t.billed_provenance_label().to_owned()
    } else if r.by_billing.contains_key(&BillingMode::SubscriptionOAuth)
        || !r.subscription_roi.is_empty()
    {
        "OAuth plan / unreported".to_owned()
    } else if colab_zero_api {
        if colab_is_free {
            "$0 API · Colab Free".to_owned()
        } else if let Some(m) = colab.plan_monthly_usd.filter(|&v| v > 0.0) {
            format!("$0 API · Colab ({}/mo plan)", fmt_usd_short(m))
        } else {
            "$0 API · Colab Compute Units".to_owned()
        }
    } else {
        t.billed_provenance_label().to_owned()
    };

    show_instrument_card(ui, p, Some(pill_tone), |ui| {
        ui.set_min_height(HERO_CARD_INNER_MIN_H);
        ui.horizontal(|ui| {
            ui.label(design::caption("ACTUAL PAID · MARKET VALUE", p.muted));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                badge(ui, &pill_text, pill_tone, p);
            });
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                let has_plan_or_self_hosted = r.by_billing.keys().any(|m| {
                    matches!(
                        m,
                        BillingMode::FreeApi
                            | BillingMode::SubscriptionOAuth
                            | BillingMode::ColabCompute
                            | BillingMode::LocalSelfHosted
                            | BillingMode::CloudSelfHosted
                    )
                });
                let (billed_headline, billed_col) = if colab_cu_billed {
                    (
                        format!("~{:.2} CU", colab.estimated_cu_burned),
                        p.ink_on(p.blue, p.panel),
                    )
                } else if t.has_unknown_cost() {
                    (
                        fmt_billed_usd(t.actual_billed_usd, t.unreported_cost_calls),
                        p.ink_on(p.amber, p.panel),
                    )
                } else if t.actual_billed_usd > 0.0 {
                    (fmt_usd(t.actual_billed_usd), p.ink_on(p.amber, p.panel))
                } else if t.measured_cost_calls > 0 {
                    (fmt_usd(t.actual_billed_usd), p.ink_on(p.green, p.panel))
                } else if has_plan_or_self_hosted {
                    ("Unbilled / plan".to_owned(), p.ink_on(p.muted, p.panel))
                } else {
                    ("$0.00".to_owned(), p.ink_on(p.muted, p.panel))
                };
                let billed_tip_val = if colab_cu_billed {
                    format!("$0.00 API · ~{:.2} CU", colab.estimated_cu_burned)
                } else if !t.has_unknown_cost()
                    && t.actual_billed_usd <= 1e-9
                    && t.measured_cost_calls == 0
                {
                    if has_plan_or_self_hosted {
                        "Unbilled / plan".to_owned()
                    } else {
                        "$0.00".to_owned()
                    }
                } else {
                    fmt_billed_usd(t.actual_billed_usd, t.unreported_cost_calls)
                };
                ui.label(design::semibold(billed_headline, 23.0_f32).color(billed_col))
                    .on_hover_ui(|ui| {
                        let mut tip = format!(
                            "Direct API spend: {billed_tip_val} (measured {} across {} {}, est. {})",
                            fmt_usd(t.measured_billed_usd),
                            t.measured_cost_calls,
                            plural(t.measured_cost_calls, "call", "calls"),
                            fmt_usd(t.estimated_billed_usd),
                        );
                        if t.unreported_cost_calls > 0 {
                            tip.push_str(&format!(
                                "\nUnknown/unreported cost: {} {}",
                                t.unreported_cost_calls,
                                plural(t.unreported_cost_calls, "call", "calls"),
                            ));
                        }
                        if t.uncertain_calls > 0 {
                            tip.push_str(&format!(
                                "\nUncertain (Lane C): {} {} dispatched before crash — remote provider tokens & cost unknown",
                                t.uncertain_calls,
                                plural(t.uncertain_calls, "call", "calls"),
                            ));
                        }
                        if colab.calls > 0 || colab.estimated_cu_burned > 0.005 {
                            let cu_cost_note = if colab_is_free {
                                "$0.00 on Colab Free".to_owned()
                            } else if let Some(m) = colab.plan_monthly_usd.filter(|&v| v > 0.0) {
                                format!(
                                    "covered by {}/mo plan (~{} ref CU value)",
                                    fmt_usd_short(m),
                                    fmt_usd(colab.estimated_cu_cost_usd),
                                )
                            } else {
                                format!("~{} est. CU cost", fmt_usd(colab.estimated_cu_cost_usd))
                            };
                            tip.push_str(&format!(
                                "\nGoogle Colab Compute Units: ~{:.2} CU ({cu_cost_note})",
                                colab.estimated_cu_burned,
                            ));
                        }
                        ui.label(tip);
                    });
                ui.add(
                    egui::Label::new(
                        RichText::new(&provenance_label).size(11.0).color(p.muted),
                    )
                    .truncate(),
                )
                .on_hover_text(&provenance_label);
            });
            ui.add_space(10.0);
            let (div_r, _) = ui.allocate_exact_size(vec2(1.0, 38.0), Sense::hover());
            ui.painter()
                .vline(div_r.center().x, div_r.y_range(), Stroke::new(1.0_f32, p.hairline));
            ui.add_space(10.0);
            ui.vertical(|ui| {
                let mkt_headline = fmt_market_equiv_usd(
                    t.market_equiv_usd,
                    t.total_tokens,
                    t.unreported_token_calls,
                );
                let mkt_col = if t.has_unknown_tokens() && t.total_tokens == 0 {
                    p.ink_on(p.amber, p.panel)
                } else {
                    p.ink_on(p.accent, p.panel)
                };
                ui.label(design::semibold(mkt_headline, 23.0_f32).color(mkt_col));
                ui.add(
                    egui::Label::new(
                        RichText::new("Commercial API equiv.")
                            .size(11.0)
                            .color(p.muted),
                    )
                    .truncate(),
                );
            });
        });

        ui.add_space(10.0);
        ui.add(
            egui::Label::new(RichText::new(&footer_text).size(11.0).color(p.muted)).truncate(),
        )
        .on_hover_text(&footer_hover);
    });
}

fn show_billing_mix_compact_card(
    ui: &mut Ui,
    ctrl: &mut TrackerController,
    r: &TrackerRollup,
    p: theme::Palette,
) {
    show_section_card(ui, p, Some(p.teal), |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(design::semibold("Billing Modes & Hosting Controls", 15.0_f32).color(p.text));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if frameless_link(ui, "Configure Cloud / Credits / Rates →", p.accent, p) {
                    ctrl.tab = TrackerTab::Economics;
                }
            });
        });
        ui.add_space(8.0);
        if r.by_billing.is_empty() {
            ui.label(RichText::new("No calls recorded yet.").color(p.muted));
            return;
        }
        for (&mode, bucket) in &r.by_billing {
            let tone = billing_color(mode, p);
            let mut note_parts = Vec::new();
            if bucket.uncertain_calls > 0 {
                note_parts.push(format!("{} uncertain", bucket.uncertain_calls));
            }
            if bucket.abandoned > 0 {
                note_parts.push(format!("{} abandoned", bucket.abandoned));
            }
            let ab_note = if note_parts.is_empty() {
                String::new()
            } else {
                format!(" ({})", note_parts.join(", "))
            };
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                badge(ui, mode.short_badge(), tone, p);
                ui.label(
                    design::semibold(
                        format!(
                            "{} tok · {} {}{ab_note}",
                            fmt_tokens_with_unknown(
                                bucket.total_tokens,
                                bucket.unreported_token_calls
                            ),
                            fmt_int(bucket.calls),
                            plural(bucket.calls, "call", "calls"),
                        ),
                        11.5_f32,
                    )
                    .color(p.text),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let right_text = if mode == BillingMode::ColabCompute
                        && bucket.actual_billed_usd <= 1e-9
                        && !bucket.has_unknown_cost()
                        && r.colab_summary.estimated_cu_burned > 0.005
                    {
                        format!(
                            "$0 API · ~{:.2} CU · Market {}",
                            r.colab_summary.estimated_cu_burned,
                            fmt_market_equiv_usd(
                                bucket.market_equiv_usd,
                                bucket.total_tokens,
                                bucket.unreported_token_calls,
                            )
                        )
                    } else {
                        let billed_summary = if !bucket.has_unknown_cost()
                            && bucket.actual_billed_usd <= 1e-9
                            && bucket.measured_cost_calls == 0
                        {
                            match mode {
                                BillingMode::FreeApi
                                | BillingMode::SubscriptionOAuth
                                | BillingMode::CloudSelfHosted
                                | BillingMode::ColabCompute
                                | BillingMode::LocalSelfHosted => "Plan / unbilled".to_owned(),
                                BillingMode::PayPerToken => "Cost unknown".to_owned(),
                            }
                        } else {
                            let billed_tag = billed_spend_tag(bucket, "Est. API", "Billed");
                            format!(
                                "{billed_tag} {}",
                                fmt_billed_usd(
                                    bucket.actual_billed_usd,
                                    bucket.unreported_cost_calls,
                                )
                            )
                        };
                        format!(
                            "{billed_summary} · Market {}",
                            fmt_market_equiv_usd(
                                bucket.market_equiv_usd,
                                bucket.total_tokens,
                                bucket.unreported_token_calls,
                            )
                        )
                    };
                    let right_tone = if bucket.has_unknown_cost() {
                        p.amber
                    } else {
                        tone
                    };
                    ui.label(
                        RichText::new(right_text)
                            .monospace()
                            .size(11.0)
                            .color(p.ink_on(right_tone, p.panel)),
                    );
                });
            });
            ui.add_space(4.0);
        }
        ui.add_space(4.0);
        let verified_digest: Vec<String> = r
            .accounts
            .iter()
            .filter_map(|a| {
                let lbl = a.verified_plan_label.as_deref()?;
                let price = match a.verified_monthly_usd {
                    Some(m) if m > 0.0 => format!(" ({}/mo)", fmt_usd_short(m)),
                    Some(_) => " ($0)".to_owned(),
                    None => String::new(),
                };
                Some(format!("{lbl}{price}"))
            })
            .collect();
        if !verified_digest.is_empty() {
            ui.label(
                RichText::new(format!(
                    "Verified live plans: {}",
                    verified_digest.join(" · ")
                ))
                .size(11.0)
                .color(p.ink_on(p.teal, p.panel)),
            );
        }
        if let Some(sub) = r.subscription_roi.first() {
            let m_txt = sub
                .value_multiplier
                .map(|m| format!("{m:.1}× market value"))
                .unwrap_or_else(|| "active".to_owned());
            ui.label(
                RichText::new(format!(
                    "Paid OAuth plan: {} ({}/mo) · {m_txt}",
                    sub.plan_label,
                    fmt_usd_short(sub.monthly_usd)
                ))
                .size(11.0)
                .color(p.ink_on(p.purple, p.panel)),
            );
        }
        if r.cloud_summary.total_credit_pool_usd > 0.0 || !r.cloud_summary.instances.is_empty() {
            let inst_n = r.cloud_summary.instances.len();
            ui.label(
                RichText::new(format!(
                    "Cloud credits & deployments: {inst_n} {} · {} used / {} left",
                    plural(inst_n as u64, "instance", "instances"),
                    fmt_usd(r.cloud_summary.total_credits_used_usd),
                    fmt_usd(r.cloud_summary.total_credits_remaining_usd)
                ))
                .size(11.0)
                .color(p.ink_on(p.blue, p.panel)),
            );
        }
        if r.colab_summary.calls > 0 || r.colab_summary.live_balance_cu.is_some() {
            let bal_part = r
                .colab_summary
                .live_balance_cu
                .map(|b| format!(" · {b:.1} CU left"))
                .unwrap_or_default();
            ui.label(
                RichText::new(format!(
                    "Google Colab CLI: {} tok ({} {}) · ~{:.2} CU{bal_part}",
                    compact_tokens(r.colab_summary.total_tokens),
                    fmt_int(r.colab_summary.calls),
                    plural(r.colab_summary.calls, "call", "calls"),
                    r.colab_summary.estimated_cu_burned,
                ))
                .size(11.0)
                .color(p.ink_on(p.blue, p.panel)),
            );
        }
        if r.local_summary.calls > 0 {
            ui.label(
                RichText::new(format!(
                    "Local ({}): {} tok ({} {}) · power {}",
                    ctrl.config.local_hosting.hardware_label,
                    compact_tokens(r.local_summary.total_tokens),
                    fmt_int(r.local_summary.calls),
                    plural(r.local_summary.calls, "call", "calls"),
                    fmt_usd(r.local_summary.actual_power_usd)
                ))
                .size(11.0)
                .color(p.ink_on(p.teal, p.panel)),
            );
        }
        ui.add_space(4.0);
        let acct_link = if r.accounts.len() == 1 {
            "Inspect 1 account & its exact task purposes →".to_owned()
        } else {
            format!(
                "Inspect all {} accounts & their exact task purposes →",
                r.accounts.len()
            )
        };
        if frameless_link(ui, &acct_link, p.teal, p) {
            ctrl.tab = TrackerTab::Accounts;
        }
    });
}
