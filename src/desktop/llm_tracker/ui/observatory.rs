//! Tab 1: Observatory layout (Quota Strip, Radial Instrument Cluster, Charts, Billing Mix).

use super::{
    charts::{
        paint_cache_arc_dial_instrument, show_daily_and_timeline_card,
        show_latency_histogram_card, show_persona_constellation_card, show_sankey_flow_ribbon_card,
    },
    compact_tokens,
    fmt::{
        badge, billed_spend_tag, billing_color, clickable_semantic_chip, clip_str,
        colab_cu_balance_tone, colab_live_status_badge, colab_unprobed_status_badge,
        fmt_billed_usd, fmt_market_equiv_usd, fmt_raw_bytes_compact, fmt_raw_bytes_summary,
        fmt_tokens_with_unknown, fmt_usd_compact_delta, frameless_link, legend_dot, plural,
        responsive_two_col, show_instrument_card, show_section_card, HERO_CARD_INNER_MIN_H,
    },
    fmt_duration_ms, fmt_hours_human, fmt_int, fmt_usd, fmt_usd_short,
};
use super::super::{
    pricing::{now_unix, BillingMode},
    store::{
        fmt_relative_age, fmt_utc_datetime, MetricBucket, QuotaAlert, TrackerRollup, TrackerScope,
    },
    CallFilter, TrackerAction, TrackerController, TrackerTab,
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
    has_audit_tab: bool,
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
        ui.add_space(8.0);
    }

    // 1b. Compact Fabric Safety & Quota Strip (styled identically to `paint_compact_colab_status_strip`)
    if paint_compact_fabric_safety_strip(ui, r, p) {
        ui.add_space(8.0);
    }

    // 2. SIGNATURE VISUAL #1: Radial Instrument Cluster (Token Observatory + Vernier 240° Cache Dial + Spend/Value Bridge)
    show_radial_instrument_cluster(ui, ctrl, r, has_workspace_context, has_audit_tab, p);
    ui.add_space(8.0);

    // 3. SIGNATURE VISUAL #2: Interactive 3-Column Sankey Flow Ribbon (`ACCOUNT → MODEL → PURPOSE / PERSONA`)
    show_sankey_flow_ribbon_card(ui, ctrl, &r.flow, &r.flow_by_persona, p);
    ui.add_space(8.0);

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
        ui.add_space(8.0);
    } else if has_constellation {
        show_persona_constellation_card(ui, ctrl, &r.personas, p);
        ui.add_space(8.0);
    } else if has_latency {
        show_latency_histogram_card(ui, &r.latency_hist, p);
        ui.add_space(8.0);
    }

    // 5. Clickable Daily Calendar Strip + Real-Date Chronological Timeline
    show_daily_and_timeline_card(ui, ctrl, r, p);
    ui.add_space(8.0);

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
    if !has_active && show_colab_quota && !show_openrouter_quota {
        paint_compact_colab_status_strip(ui, ctrl, r, p);
        return;
    }
    let has_true_quota_alert = active_alerts.iter().any(|a| {
        !a.is_colab_disconnect
            && a.http_status != 502
            && !(a.is_cooldown && !a.is_quota_exhausted && !a.is_circuit_breaker)
    });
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
                let is_soft_cooldown =
                    alert.is_cooldown && !alert.is_quota_exhausted && !alert.is_circuit_breaker;
                let alert_tone = if is_disconnect || is_soft_cooldown {
                    p.amber
                } else {
                    p.coral
                };
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let alert_badge = if alert.is_circuit_breaker {
                        "CIRCUIT BREAKER OPEN".to_owned()
                    } else if alert.is_cooldown {
                        "SURFACE COOLDOWN".to_owned()
                    } else if alert.is_daily_free_limit {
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
                    let age_str = fmt_relative_age(alert.last_seen_unix, now_unix());
                    ui.label(
                        design::semibold(
                            format!(
                                "{}  ·  {}  ·  {age_str} ({hits_str})",
                                alert.account_display,
                                alert.model,
                            ),
                            12.0_f32,
                        )
                        .color(p.text),
                    )
                    .on_hover_text(format!(
                        "Active cooldown / incident last seen at {}",
                        fmt_utc_datetime(alert.last_seen_unix)
                    ));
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
                ui.painter().rect_stroke(
                    rect,
                    CornerRadius::same(3),
                    Stroke::new(0.6_f32, p.hairline),
                    egui::StrokeKind::Inside,
                );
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
                        let (lbl, tone, tip) = colab_unprobed_status_badge(ctrl, p);
                        badge(ui, lbl, tone, p).on_hover_text(tip);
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
                        .unwrap_or(if bal > 100.0 { 500.0 } else { 100.0 })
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

fn paint_compact_colab_status_strip(
    ui: &mut Ui,
    ctrl: &TrackerController,
    r: &TrackerRollup,
    p: theme::Palette,
) {
    let colab = &r.colab_summary;
    let colab_running = ctrl.is_colab_runtime_running();
    let colab_is_free = colab.plan_monthly_usd.is_some_and(|m| m <= 0.0);
    let bg = p
        .panel
        .lerp_to_gamma(p.blue, if p.dark { 0.07 } else { 0.04 });

    egui::Frame::new()
        .fill(bg)
        .stroke(Stroke::new(0.85_f32, p.border))
        .corner_radius(CornerRadius::same(7))
        .inner_margin(egui::Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().interact_size.y = 18.0;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 7.0;

                // Status dot + compact Colab identity
                let (dot_r, _) = ui.allocate_exact_size(vec2(7.0, 18.0), Sense::hover());
                let dot_col = if colab_running { p.green } else { p.muted };
                ui.painter()
                    .circle_filled(dot_r.center(), 3.2, p.ink_on(dot_col, bg));

                let acct_lbl = match &colab.live_account_email {
                    Some(email) => format!("Colab · {email}"),
                    None => "Google Colab CLI".to_owned(),
                };
                ui.label(design::semibold(acct_lbl, 11.5_f32).color(p.text));

                // Honest runtime state badge (`Running` vs `Stopped`)
                if colab_running {
                    let run_lbl = match colab.live_consumption_rate_hourly.filter(|&v| v > 0.0) {
                        Some(rate) => format!("Running · {rate:.2} CU/hr"),
                        None => "Running".to_owned(),
                    };
                    badge(ui, &run_lbl, p.green, p);
                } else {
                    badge(ui, "Stopped", p.muted, p).on_hover_text(
                        "No active Google Colab runtime running · 0.00 CU/hr current burn.",
                    );
                }

                if let Some(plan_lbl) = &colab.plan_label {
                    if !plan_lbl.eq_ignore_ascii_case("google colab cli") {
                        badge(ui, plan_lbl, p.purple, p);
                    }
                }

                // Live CU balance + inline 56px mini bar (single-row ~28px strip)
                if let Some(bal) = colab.live_balance_cu {
                    let denom = colab
                        .included_monthly_cu
                        .filter(|&v| v > 0.0)
                        .unwrap_or(if bal > 100.0 { 500.0 } else { 100.0 })
                        .max(bal)
                        .max(1.0);
                    let rem_ratio = (bal / denom).clamp(0.0, 1.0) as f32;
                    let bar_tone = colab_cu_balance_tone(bal, colab_is_free, p);
                    let bal_txt = match colab.included_monthly_cu.filter(|&v| v > 0.0) {
                        Some(inc) => format!("{bal:.1}/{inc:.0} CU"),
                        None => format!("{bal:.1} CU left"),
                    };
                    ui.label(design::mono_bold(&bal_txt, 11.0_f32).color(p.ink_on(bar_tone, bg)));
                    let (bar_rect, bar_resp) =
                        ui.allocate_exact_size(vec2(56.0, 5.0), Sense::hover());
                    ui.painter()
                        .rect_filled(bar_rect, CornerRadius::same(2), p.plinth);
                    if rem_ratio > 0.0 {
                        ui.painter().rect_filled(
                            Rect::from_min_size(
                                bar_rect.min,
                                vec2((bar_rect.width() * rem_ratio).max(3.0), bar_rect.height()),
                            ),
                            CornerRadius::same(2),
                            bar_tone,
                        );
                    }
                    bar_resp.on_hover_ui(|ui| {
                        let eta_line = colab
                            .live_consumption_rate_hourly
                            .filter(|&rate| colab_running && rate > 0.001)
                            .map(|rate| {
                                format!(
                                    "\nEst. remaining runtime at current burn: {:.1}h",
                                    bal / rate
                                )
                            })
                            .unwrap_or_default();
                        let probed_line = colab
                            .live_probed_unix
                            .map(|ts| format!("\nLast probed: {}", fmt_utc_datetime(ts)))
                            .unwrap_or_default();
                        ui.label(format!(
                            "Google Colab Compute Units: {bal:.2} CU (scale {denom:.0} CU){eta_line}\nScope burn: ~{:.2} CU across {} {}{probed_line}",
                            colab.estimated_cu_burned,
                            fmt_int(colab.calls),
                            plural(colab.calls, "call", "calls"),
                        ));
                    });
                } else if let Some(live) = &ctrl.colab_live {
                    let (lbl, tone) = colab_live_status_badge(live, p);
                    badge(ui, lbl, tone, p).on_hover_text(&live.status_summary);
                } else {
                    let (lbl, tone, tip) = colab_unprobed_status_badge(ctrl, p);
                    badge(ui, lbl, tone, p).on_hover_text(tip);
                }

                // Right-aligned calibrated scope burn
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let scope_txt = if colab.estimated_cu_burned > 0.005 {
                        if colab_is_free {
                            format!("Scope: ~{:.2} CU ($0 Free)", colab.estimated_cu_burned)
                        } else if colab.estimated_cu_cost_usd > 0.0001 {
                            format!(
                                "Scope: ~{:.2} CU (~{} est.)",
                                colab.estimated_cu_burned,
                                fmt_usd_short(colab.estimated_cu_cost_usd),
                            )
                        } else {
                            format!("Scope: ~{:.2} CU", colab.estimated_cu_burned)
                        }
                    } else {
                        "Scope: 0 CU".to_owned()
                    };
                    ui.label(
                        RichText::new(scope_txt)
                            .monospace()
                            .size(11.0)
                            .color(p.muted),
                    )
                    .on_hover_ui(|ui| {
                        let obs_line = colab
                            .observed_cu_delta
                            .filter(|d| d.is_finite() && *d > 0.005)
                            .map(|d| format!("\nObserved receipt CU delta: {d:.2} CU"))
                            .unwrap_or_default();
                        ui.label(format!(
                            "Calibrated merged wall-clock scope burn: ~{:.2} CU across {:.2}h ({} {}){obs_line}",
                            colab.estimated_cu_burned,
                            colab.billed_hours,
                            fmt_int(colab.calls),
                            plural(colab.calls, "call", "calls"),
                        ));
                    });
                });
            });
        });
}

fn paint_compact_fabric_safety_strip(
    ui: &mut Ui,
    r: &TrackerRollup,
    p: theme::Palette,
) -> bool {
    use super::super::store::{fabric_surface_display_name, fmt_fabric_remaining};
    use ai_personas::fabric::{PoolHealthState, PoolSurfaceKind, SurfaceSafetySnapshot};

    let now = now_unix();
    let is_breaker = |s: &SurfaceSafetySnapshot| -> bool {
        s.circuit_breaker
            .as_ref()
            .is_some_and(|cb| cb.requires_manual_reset || cb.reset_at_unix > now)
            || matches!(
                &s.health,
                PoolHealthState::CircuitOpen {
                    reset_at_unix,
                    requires_manual_reset,
                    ..
                } if *requires_manual_reset || *reset_at_unix > now
            )
    };
    let is_degraded = |s: &SurfaceSafetySnapshot| -> bool {
        is_breaker(s)
            || match &s.health {
                PoolHealthState::Cooldown { reset_at_unix, .. }
                | PoolHealthState::Exhausted { reset_at_unix } => *reset_at_unix > now,
                PoolHealthState::RateLimited { retry_after_unix } => *retry_after_unix > now,
                PoolHealthState::Unauthenticated | PoolHealthState::Disconnected { .. } => true,
                PoolHealthState::Healthy | PoolHealthState::CircuitOpen { .. } => false,
            }
    };

    let mut visible: Vec<&SurfaceSafetySnapshot> = r
        .fabric_surfaces
        .iter()
        .filter(|s| {
            !s.explicitly_disabled
                || is_degraded(s)
                || s.active_inflight > 0
                || s.used_last_day > 0
        })
        .collect();
    let browser_pair = super::fmt_browser_tier_preset_pair(
        r.browser_plan_tier.as_deref(),
        r.browser_budget_preset.as_deref(),
    );
    let has_standalone_browser_budget = r.browser_budget.is_some()
        && !visible
            .iter()
            .any(|s| s.surface == PoolSurfaceKind::GeminiWebTasks);
    let has_route = r.fabric_routing_strategy.is_some();
    let has_portfolio = r.subscription_portfolio.verified_monthly_usd > 0.0;
    let has_delegated = r.delegated_tasks_total > 0;
    if visible.is_empty()
        && !has_route
        && browser_pair.is_none()
        && !has_standalone_browser_budget
        && !has_portfolio
        && !has_delegated
    {
        return false;
    }
    let surface_rank = |s: &SurfaceSafetySnapshot| -> u8 {
        if is_breaker(s) {
            0
        } else if is_degraded(s) {
            1
        } else if s.active_inflight > 0 {
            2
        } else if s.used_last_hour > 0 || s.used_last_day > 0 {
            3
        } else {
            4
        }
    };
    visible.sort_by(|a, b| {
        surface_rank(a)
            .cmp(&surface_rank(b))
            .then_with(|| a.surface_slug.cmp(&b.surface_slug))
    });

    let breaker_count = visible.iter().filter(|s| is_breaker(s)).count()
        + usize::from(
            has_standalone_browser_budget
                && r.browser_budget
                    .as_ref()
                    .and_then(|b| b.breaker_until_unix)
                    .is_some_and(|ts| ts > now),
        );
    let degraded_count = visible
        .iter()
        .filter(|s| !is_breaker(s) && is_degraded(s))
        .count();

    let strip_accent = if breaker_count > 0 {
        p.coral
    } else if degraded_count > 0 {
        p.amber
    } else {
        p.teal
    };
    let bg = p
        .panel
        .lerp_to_gamma(strip_accent, if p.dark { 0.07 } else { 0.04 });

    egui::Frame::new()
        .fill(bg)
        .stroke(Stroke::new(0.85_f32, p.border))
        .corner_radius(CornerRadius::same(7))
        .inner_margin(egui::Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().interact_size.y = 18.0;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 4.0);

                let (dot_r, _) = ui.allocate_exact_size(vec2(7.0, 18.0), Sense::hover());
                ui.painter()
                    .circle_filled(dot_r.center(), 3.2, p.ink_on(strip_accent, bg));

                ui.label(design::semibold("Fabric Safety", 11.5_f32).color(p.text));

                if let Some(strat) = r.fabric_routing_strategy.as_deref() {
                    let strat_lbl = super::fmt_routing_strategy_label(strat);
                    let strat_norm = strat.trim().to_ascii_lowercase().replace('-', "_");
                    let strat_tone = match strat_norm.as_str() {
                        "zero_retention" | "zeroretention" | "private_only" | "confidential" => {
                            p.purple
                        }
                        "max_value" | "maxvalue" => p.teal,
                        _ => p.blue,
                    };
                    let strat_tip = match strat_norm.as_str() {
                        "max_value" | "maxvalue" => {
                            "Active Fabric routing strategy: Max Value — prioritizes included subscription capacity and zero-marginal-cost pools."
                        }
                        "zero_retention" | "zeroretention" | "private_only" | "confidential" => {
                            "Active Fabric routing strategy: Zero-Retention — restricts routing to zero-retention APIs and self-hosted private compute."
                        }
                        _ => {
                            "Active Fabric routing strategy from fabric.sqlite balancing cost, headroom, queue depth, and latency."
                        }
                    };
                    badge(ui, &format!("Route: {strat_lbl}"), strat_tone, p)
                        .on_hover_text(strat_tip);
                }

                if let Some(pair) = &browser_pair {
                    let tier_is_paid = r.browser_plan_tier.as_deref().is_some_and(|t| {
                        let l = t.to_ascii_lowercase();
                        l.contains("ultra") || l.contains("pro") || l.contains("advanced")
                    });
                    let br_tone = if tier_is_paid { p.purple } else { p.teal };
                    let br_ctx =
                        super::fabric_tooltip_ctx(r, PoolSurfaceKind::GeminiWebTasks.surface_slug());
                    badge(ui, &format!("Browser: {pair}"), br_tone, p)
                        .on_hover_text(super::browser_profile_tooltip(&br_ctx, now));
                }

                for snap in &visible {
                    let short = fabric_surface_display_name(snap.surface);
                    let tip_ctx = super::fabric_tooltip_ctx(r, &snap.surface_slug);
                    let tip = super::surface_safety_tooltip(snap, &tip_ctx, now);

                    let active_cb = snap
                        .circuit_breaker
                        .as_ref()
                        .filter(|cb| cb.requires_manual_reset || cb.reset_at_unix > now);

                    let (pill_text, pill_tone) = if let Some(cb) = active_cb {
                        let rem = (cb.reset_at_unix > now)
                            .then(|| fmt_fabric_remaining(cb.reset_at_unix.saturating_sub(now)));
                        let txt = match rem {
                            Some(r) => format!("{short} · BREAKER · COOLDOWN {r}"),
                            None => format!("{short} · BREAKER · RESET"),
                        };
                        (txt, p.coral)
                    } else {
                        match &snap.health {
                            PoolHealthState::CircuitOpen {
                                reset_at_unix,
                                requires_manual_reset,
                                ..
                            } if *requires_manual_reset || *reset_at_unix > now => {
                                let rem = (*reset_at_unix > now).then(|| {
                                    fmt_fabric_remaining(reset_at_unix.saturating_sub(now))
                                });
                                let txt = match rem {
                                    Some(r) => format!("{short} · BREAKER · COOLDOWN {r}"),
                                    None => format!("{short} · BREAKER · RESET"),
                                };
                                (txt, p.coral)
                            }
                            PoolHealthState::Exhausted { reset_at_unix }
                                if *reset_at_unix > now =>
                            {
                                let r = fmt_fabric_remaining(reset_at_unix.saturating_sub(now));
                                (format!("{short} · EXHAUSTED · {r}"), p.coral)
                            }
                            PoolHealthState::Cooldown { reset_at_unix, .. }
                                if *reset_at_unix > now =>
                            {
                                let r = fmt_fabric_remaining(reset_at_unix.saturating_sub(now));
                                (format!("{short} · COOLDOWN {r}"), p.amber)
                            }
                            PoolHealthState::RateLimited { retry_after_unix }
                                if *retry_after_unix > now =>
                            {
                                let r = fmt_fabric_remaining(retry_after_unix.saturating_sub(now));
                                (format!("{short} · COOLDOWN {r}"), p.amber)
                            }
                            PoolHealthState::Unauthenticated => {
                                (format!("{short} · UNAUTH"), p.coral)
                            }
                            PoolHealthState::Disconnected { .. } => {
                                (format!("{short} · OFFLINE"), p.amber)
                            }
                            _ => match snap.surface {
                                PoolSurfaceKind::GeminiWebTasks => {
                                    let (h_used, h_cap, d_used, d_cap) =
                                        super::browser_budget_counts(
                                            Some(snap),
                                            r.browser_budget.as_ref(),
                                        );
                                    let mut parts = vec![short.to_owned()];
                                    if snap.active_inflight > 0 {
                                        parts.push(format!(
                                            "{}/{}",
                                            snap.active_inflight,
                                            snap.envelope.max_concurrent_inflight
                                        ));
                                    }
                                    if h_cap > 0 {
                                        parts.push(format!("{h_used}/{h_cap}h"));
                                    } else if h_used > 0 {
                                        parts.push(format!("{h_used}h"));
                                    }
                                    if d_cap > 0 {
                                        parts.push(format!("{d_used}/{d_cap}d"));
                                    } else if d_used > 0 {
                                        parts.push(format!("{d_used}d"));
                                    }
                                    let at_cap = (h_cap > 0 && h_used >= h_cap)
                                        || (d_cap > 0 && d_used >= d_cap);
                                    let near_cap = (h_cap > 0
                                        && h_used.saturating_mul(5) >= h_cap.saturating_mul(4))
                                        || (d_cap > 0
                                            && d_used.saturating_mul(5) >= d_cap.saturating_mul(4));
                                    let mut tone = if at_cap
                                        || near_cap
                                        || (snap.active_inflight
                                            >= snap.envelope.max_concurrent_inflight
                                            && snap.envelope.max_concurrent_inflight > 0)
                                    {
                                        p.amber
                                    } else if snap.active_inflight > 0
                                        || h_used > 0
                                        || d_used > 0
                                    {
                                        p.teal
                                    } else {
                                        p.muted
                                    };
                                    if let Some(h) = snap.headroom.filter(|v| v.is_finite()) {
                                        let pct = (h.clamp(0.0, 1.0) * 100.0).round();
                                        if pct < 20.0 {
                                            tone = p.coral;
                                        } else if pct < 50.0 && tone != p.coral {
                                            tone = p.amber;
                                        }
                                    }
                                    (parts.join(" · "), tone)
                                }
                                PoolSurfaceKind::ColabCu => {
                                    let rem_opt = snap
                                        .remaining_units
                                        .filter(|v| v.is_finite())
                                        .or_else(|| {
                                            r.colab_summary
                                                .live_balance_cu
                                                .filter(|v| v.is_finite())
                                        });
                                    let inc_opt = snap
                                        .total_units
                                        .filter(|v| v.is_finite() && *v > 0.0)
                                        .or_else(|| {
                                            r.colab_summary
                                                .included_monthly_cu
                                                .filter(|v| v.is_finite() && *v > 0.0)
                                        })
                                        .or_else(|| {
                                            r.enrolled_subscriptions
                                                .iter()
                                                .find(|s| {
                                                    s.enabled
                                                        && s.surface == PoolSurfaceKind::ColabCu
                                                })
                                                .and_then(|s| s.included_units)
                                        });
                                    let is_free = r
                                        .colab_summary
                                        .plan_monthly_usd
                                        .is_some_and(|m| m <= 0.0);
                                    let mut parts = vec!["Colab CU".to_owned()];
                                    if snap.active_inflight > 0 {
                                        parts.push(format!(
                                            "{}/{}",
                                            snap.active_inflight,
                                            snap.envelope.max_concurrent_inflight
                                        ));
                                    }
                                    let tone = match (rem_opt, inc_opt) {
                                        (Some(rem), Some(inc)) => {
                                            parts.push(format!("{rem:.0}/{inc:.0} CU"));
                                            colab_cu_balance_tone(rem, is_free, p)
                                        }
                                        (Some(rem), None) => {
                                            parts.push(format!("{rem:.0} CU"));
                                            colab_cu_balance_tone(rem, is_free, p)
                                        }
                                        (None, _) => {
                                            if snap.active_inflight == 0 {
                                                parts.push(format!(
                                                    "{}/{}",
                                                    snap.active_inflight,
                                                    snap.envelope.max_concurrent_inflight
                                                ));
                                            }
                                            if let Some(h) =
                                                snap.headroom.filter(|v| v.is_finite())
                                            {
                                                let pct = (h.clamp(0.0, 1.0) * 100.0).round();
                                                parts.push(format!("{pct:.0}%"));
                                                if pct < 20.0 {
                                                    p.coral
                                                } else if pct < 50.0 {
                                                    p.amber
                                                } else {
                                                    p.blue
                                                }
                                            } else if snap.active_inflight > 0 {
                                                p.blue
                                            } else {
                                                p.muted
                                            }
                                        }
                                    };
                                    (parts.join(" · "), tone)
                                }
                                _ => {
                                    let is_cli_or_codex = matches!(
                                        snap.surface,
                                        PoolSurfaceKind::Antigravity
                                            | PoolSurfaceKind::GeminiCli
                                            | PoolSurfaceKind::OpenCode
                                            | PoolSurfaceKind::ClaudeSubscription
                                            | PoolSurfaceKind::CodexAcp
                                            | PoolSurfaceKind::ChatgptCodexResponses
                                    );
                                    let mut parts = vec![
                                        short.to_owned(),
                                        format!(
                                            "{}/{}",
                                            snap.active_inflight,
                                            snap.envelope.max_concurrent_inflight
                                        ),
                                    ];
                                    if let Some(rpm) = snap.envelope.max_requests_per_minute {
                                        if snap.used_last_minute > 0
                                            || !is_cli_or_codex
                                            || (snap.envelope.max_requests_per_hour.is_none()
                                                && snap.envelope.max_requests_per_day.is_none())
                                        {
                                            parts.push(format!(
                                                "{}/{rpm} RPM",
                                                snap.used_last_minute
                                            ));
                                        }
                                    }
                                    if let Some(rph) =
                                        snap.envelope.max_requests_per_hour.filter(|&v| v > 0)
                                    {
                                        if snap.used_last_hour > 0 || is_cli_or_codex {
                                            parts.push(format!("{}/{rph}h", snap.used_last_hour));
                                        }
                                    }
                                    if let Some(rpd) = snap.envelope.max_requests_per_day {
                                        if snap.used_last_day > 0 || is_cli_or_codex {
                                            parts.push(format!("{}/{rpd}d", snap.used_last_day));
                                        }
                                    } else if snap.used_last_day > 0 && is_cli_or_codex {
                                        parts.push(format!("{}d", snap.used_last_day));
                                    }
                                    let day_at_cap = snap
                                        .envelope
                                        .max_requests_per_day
                                        .is_some_and(|rpd| rpd > 0 && snap.used_last_day >= rpd);
                                    let day_near_cap = snap.envelope.max_requests_per_day.is_some_and(
                                        |rpd| {
                                            rpd > 0
                                                && snap.used_last_day.saturating_mul(5)
                                                    >= rpd.saturating_mul(4)
                                        },
                                    );
                                    let hour_at_cap = snap
                                        .envelope
                                        .max_requests_per_hour
                                        .is_some_and(|rph| rph > 0 && snap.used_last_hour >= rph);
                                    let hour_near_cap = snap
                                        .envelope
                                        .max_requests_per_hour
                                        .is_some_and(|rph| {
                                            rph > 0
                                                && snap.used_last_hour.saturating_mul(5)
                                                    >= rph.saturating_mul(4)
                                        });
                                    let rpm_at_cap = snap
                                        .envelope
                                        .max_requests_per_minute
                                        .is_some_and(|rpm| rpm > 0 && snap.used_last_minute >= rpm);
                                    // Local ToS velocity caps on a healthy surface render in calm amber,
                                    // reserving coral for genuine upstream exhaustion / breakers / <20% headroom.
                                    let mut tone = if day_at_cap
                                        || hour_at_cap
                                        || rpm_at_cap
                                        || day_near_cap
                                        || hour_near_cap
                                        || (snap.active_inflight
                                            >= snap.envelope.max_concurrent_inflight
                                            && snap.envelope.max_concurrent_inflight > 0)
                                    {
                                        p.amber
                                    } else if snap.active_inflight > 0
                                        || snap.used_last_hour > 0
                                        || snap.used_last_day > 0
                                        || snap.headroom.is_some()
                                    {
                                        p.teal
                                    } else {
                                        p.muted
                                    };
                                    if let Some(h) = snap.headroom.filter(|v| v.is_finite()) {
                                        let pct = (h.clamp(0.0, 1.0) * 100.0).round();
                                        parts.push(format!("{pct:.0}%"));
                                        if pct < 20.0 {
                                            tone = p.coral;
                                        } else if pct < 50.0 && tone != p.coral {
                                            tone = p.amber;
                                        }
                                    }
                                    (parts.join(" · "), tone)
                                }
                            },
                        }
                    };

                    badge(ui, &pill_text, pill_tone, p).on_hover_text(tip);
                }

                if has_standalone_browser_budget {
                    if let Some(b) = r.browser_budget.as_ref() {
                        let br_ctx = super::fabric_tooltip_ctx(
                            r,
                            PoolSurfaceKind::GeminiWebTasks.surface_slug(),
                        );
                        let br_tip = super::browser_profile_tooltip(&br_ctx, now);
                        let (pill_text, pill_tone) =
                            if let Some(br_ts) = b.breaker_until_unix.filter(|&ts| ts > now) {
                                let rem = fmt_fabric_remaining(br_ts.saturating_sub(now));
                                (format!("Gemini Browser · BREAKER · COOLDOWN {rem}"), p.coral)
                            } else {
                                let at_cap = (b.hourly_cap > 0 && b.hourly_used >= b.hourly_cap)
                                    || (b.daily_cap > 0 && b.daily_used >= b.daily_cap);
                                let near_cap = (b.hourly_cap > 0
                                    && b.hourly_used.saturating_mul(5)
                                        >= b.hourly_cap.saturating_mul(4))
                                    || (b.daily_cap > 0
                                        && b.daily_used.saturating_mul(5)
                                            >= b.daily_cap.saturating_mul(4));
                                let tone = if at_cap {
                                    p.coral
                                } else if near_cap {
                                    p.amber
                                } else if b.hourly_used > 0 || b.daily_used > 0 {
                                    p.teal
                                } else {
                                    p.muted
                                };
                                (
                                    format!(
                                        "Gemini Browser · {}/{}h · {}/{}d",
                                        b.hourly_used, b.hourly_cap, b.daily_used, b.daily_cap
                                    ),
                                    tone,
                                )
                            };
                        badge(ui, &pill_text, pill_tone, p).on_hover_text(br_tip);
                    }
                }

                if r.delegated_tasks_total > 0 {
                    let wc_txt = if r.delegated_tasks_active > 0 {
                        format!(
                            "{} {} ({} active)",
                            r.delegated_tasks_total,
                            plural(r.delegated_tasks_total, "workcell", "workcells"),
                            r.delegated_tasks_active,
                        )
                    } else {
                        format!(
                            "{} {}",
                            r.delegated_tasks_total,
                            plural(r.delegated_tasks_total, "workcell", "workcells"),
                        )
                    };
                    let wc_tone = if r.delegated_tasks_active > 0 {
                        p.teal
                    } else {
                        p.muted
                    };
                    badge(ui, &wc_txt, wc_tone, p);
                }

                let port = &r.subscription_portfolio;
                if port.verified_monthly_usd > 0.0 {
                    let mo_str = fmt_usd_short(port.verified_monthly_usd);
                    let port_lbl = if let Some(mult) = port.portfolio_value_multiplier {
                        format!(
                            "Portfolio · {mult:.1}× ({}/{mo_str}/mo)",
                            fmt_usd_short(port.portfolio_market_equiv_usd),
                        )
                    } else {
                        format!("Portfolio · {mo_str}/mo")
                    };
                    let port_tone = match port.portfolio_value_multiplier {
                        Some(m) if m >= 1.0 => p.purple,
                        Some(_) => p.teal,
                        None => p.muted,
                    };
                    let port_tip = format!(
                        "Verified Subscription Portfolio ({} active {})\nVerified monthly list cost: {}/mo\nCommercial API market equivalent in scope: {}",
                        port.active_subscription_surfaces,
                        plural(
                            port.active_subscription_surfaces as u64,
                            "surface",
                            "surfaces"
                        ),
                        fmt_usd(port.verified_monthly_usd),
                        fmt_usd(port.portfolio_market_equiv_usd),
                    );
                    badge(ui, &port_lbl, port_tone, p).on_hover_text(port_tip);
                }
            });
        });
    true
}

// ───────────────────────────── SIGNATURE VISUAL #1: Radial Instrument Cluster ─────────────────────────────

fn show_radial_instrument_cluster(
    ui: &mut Ui,
    ctrl: &mut TrackerController,
    r: &TrackerRollup,
    has_workspace_context: bool,
    has_audit_tab: bool,
    p: theme::Palette,
) {
    let t = &r.total;
    let avail = ui.available_width();
    let avail_bucket = (avail / 16.0).round() as i32;

    if avail >= 920.0 {
        let row_h_id = egui::Id::new(("obs-hero-row-h", avail_bucket));
        let stored_h = ui
            .ctx()
            .data(|d| d.get_temp::<f32>(row_h_id))
            .unwrap_or(HERO_CARD_INNER_MIN_H);
        let min_h = HERO_CARD_INNER_MIN_H.max(stored_h);
        let max_nat_h = ui.columns(3, |cols| {
            let h0 = paint_token_observatory_instrument(
                &mut cols[0],
                ctrl,
                t,
                r,
                has_workspace_context,
                has_audit_tab,
                min_h,
                p,
            );
            let h1 = paint_cache_arc_dial_instrument(&mut cols[1], t, min_h, p);
            let h2 = paint_spend_value_bridge_instrument(&mut cols[2], ctrl, r, min_h, p);
            h0.max(h1).max(h2)
        });
        let target_h = HERO_CARD_INNER_MIN_H.max(max_nat_h).ceil();
        if (target_h - stored_h).abs() > 1.0 {
            let _ = design::update_layout_height_bounded(ui.ctx(), row_h_id, target_h);
        }
    } else if avail >= 580.0 {
        let _ = paint_token_observatory_instrument(
            ui,
            ctrl,
            t,
            r,
            has_workspace_context,
            has_audit_tab,
            HERO_CARD_INNER_MIN_H,
            p,
        );
        ui.add_space(8.0);
        let row2_h_id = egui::Id::new(("obs-hero-row2-h", avail_bucket));
        let stored_h = ui
            .ctx()
            .data(|d| d.get_temp::<f32>(row2_h_id))
            .unwrap_or(HERO_CARD_INNER_MIN_H);
        let min_h = HERO_CARD_INNER_MIN_H.max(stored_h);
        let max_nat_h = ui.columns(2, |cols| {
            let h1 = paint_cache_arc_dial_instrument(&mut cols[0], t, min_h, p);
            let h2 = paint_spend_value_bridge_instrument(&mut cols[1], ctrl, r, min_h, p);
            h1.max(h2)
        });
        let target_h = HERO_CARD_INNER_MIN_H.max(max_nat_h).ceil();
        if (target_h - stored_h).abs() > 1.0 {
            let _ = design::update_layout_height_bounded(ui.ctx(), row2_h_id, target_h);
        }
    } else {
        let _ = paint_token_observatory_instrument(
            ui,
            ctrl,
            t,
            r,
            has_workspace_context,
            has_audit_tab,
            HERO_CARD_INNER_MIN_H,
            p,
        );
        ui.add_space(8.0);
        let _ = paint_cache_arc_dial_instrument(ui, t, HERO_CARD_INNER_MIN_H, p);
        ui.add_space(8.0);
        let _ = paint_spend_value_bridge_instrument(ui, ctrl, r, HERO_CARD_INNER_MIN_H, p);
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_token_observatory_instrument(
    ui: &mut Ui,
    ctrl: &mut TrackerController,
    t: &MetricBucket,
    r: &TrackerRollup,
    has_workspace_context: bool,
    has_audit_tab: bool,
    min_h: f32,
    p: theme::Palette,
) -> f32 {
    let unmeasured_calls = r
        .recent_calls
        .iter()
        .filter(|ec| {
            !ec.raw.tokens_reported
                && !ec.raw.is_live
                && ec.raw.state != "abandoned_preparation"
        })
        .count() as u64;
    let unmeasured = t.unreported_token_calls.max(unmeasured_calls);

    show_instrument_card(ui, p, Some(p.teal), |ui| {
        ui.set_min_height(min_h);
        ui.vertical(|ui| {
            ui.set_width(ui.available_width());
            // Scope compact row/chip height locally to Card 1 so metric/legend/outcome rows
            // don't inherit global 28px button inflation and Card 1 equalizes with Cards 2 & 3.
            ui.spacing_mut().interact_size.y = 18.0;
            ui.spacing_mut().button_padding = vec2(6.0, 2.0);
            ui.add_space(5.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 2.0);
            ui.label(design::caption("TOKEN VOLUME", p.muted));
            if unmeasured > 0 {
                let chip_txt = format!("+ {} unmeasured ↗", fmt_int(unmeasured));
                let chip_tip = format!(
                    "{} {} did not report token counts (failed, interrupted, or provider omitted usage). Click to inspect.",
                    fmt_int(unmeasured),
                    plural(unmeasured, "call", "calls"),
                );
                if clickable_semantic_chip(ui, &chip_txt, p.amber, &chip_tip, p) {
                    if has_workspace_context && has_audit_tab {
                        ctrl.tab = TrackerTab::Audit;
                    } else {
                        ctrl.tab = TrackerTab::Calls;
                        ctrl.call_filter = if t.provider_failed > 0 {
                            CallFilter::Failed
                        } else {
                            CallFilter::All
                        };
                        ctrl.call_search.clear();
                    }
                }
            }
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
        ui.add_space(1.0);
        let (tok_headline, tok_headline_col) = if t.total_tokens > 0 {
            (compact_tokens(t.total_tokens), p.text)
        } else if unmeasured > 0 {
            ("unknown".to_owned(), p.ink_on(p.amber, p.panel))
        } else {
            ("0".to_owned(), p.muted)
        };
        ui.horizontal(|ui| {
            ui.label(design::semibold(tok_headline, 26.0_f32).color(tok_headline_col))
                .on_hover_text(if unmeasured > 0 {
                    format!(
                        "{} measured tokens (+ {} unmeasured {})",
                        fmt_int(t.total_tokens),
                        fmt_int(unmeasured),
                        plural(unmeasured, "call", "calls"),
                    )
                } else {
                    format!("{} total tokens", fmt_int(t.total_tokens))
                });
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
                let mut meta_job = egui::text::LayoutJob::default();
                meta_job.append(
                    &format!("{} thinking", compact_tokens(t.reasoning_tokens)),
                    0.0,
                    egui::TextFormat {
                        font_id: egui::FontId::proportional(11.0),
                        color: if t.reasoning_tokens > 0 {
                            p.ink_on(p.purple, p.panel)
                        } else {
                            p.muted
                        },
                        ..Default::default()
                    },
                );
                meta_job.append(
                    &format!(" · {} active", fmt_hours_human(r.active_runtime_hours)),
                    0.0,
                    egui::TextFormat {
                        font_id: egui::FontId::proportional(11.0),
                        color: p.muted,
                        ..Default::default()
                    },
                );
                ui.label(meta_job);
            });
        });
        if let (Some(compact_bytes), Some(raw_bytes)) = (
            fmt_raw_bytes_compact(t).map(|b| format!("Wire: {b}")),
            fmt_raw_bytes_summary(t),
        ) {
            ui.add(
                egui::Label::new(
                    RichText::new(compact_bytes)
                        .monospace()
                        .size(10.5)
                        .color(p.muted),
                )
                .truncate()
                .show_tooltip_when_elided(false),
            )
            .on_hover_text(format!("Bytes: {raw_bytes}"));
        }
        ui.add_space(3.0);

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

        ui.add_space(3.0);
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

        let outcome_segments = usize::from(t.accepted > 0 || t.calls == 0)
            + usize::from(t.rehearsals > 0)
            + usize::from(t.rejected > 0)
            + usize::from(t.provider_failed > 0)
            + usize::from(t.uncertain_calls > 0)
            + usize::from(t.abandoned > 0)
            + usize::from(t.in_flight > 0);
        let compact_outcomes = outcome_segments >= 5;

        ui.add_space(3.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = if compact_outcomes {
                vec2(4.5, 3.0)
            } else {
                vec2(6.0, 3.0)
            };
            if compact_outcomes {
                if (t.accepted > 0 || t.calls == 0) && t.rehearsals > 0 {
                    ui.label(
                        RichText::new(format!(
                            "{} ok · {} reh",
                            compact_tokens(t.accepted),
                            compact_tokens(t.rehearsals),
                        ))
                        .size(11.0)
                        .color(p.muted),
                    )
                    .on_hover_text(format!(
                        "{} accepted · {} {}",
                        fmt_int(t.accepted),
                        fmt_int(t.rehearsals),
                        plural(t.rehearsals, "rehearsal", "rehearsals"),
                    ));
                } else if t.accepted > 0 || t.calls == 0 {
                    ui.label(
                        RichText::new(format!("{} ok", compact_tokens(t.accepted)))
                            .size(11.0)
                            .color(p.muted),
                    )
                    .on_hover_text(format!("{} accepted", fmt_int(t.accepted)));
                } else if t.rehearsals > 0 {
                    ui.label(
                        RichText::new(format!("{} reh", compact_tokens(t.rehearsals)))
                            .size(11.0)
                            .color(p.muted),
                    )
                    .on_hover_text(format!(
                        "{} {}",
                        fmt_int(t.rehearsals),
                        plural(t.rehearsals, "rehearsal", "rehearsals"),
                    ));
                }
            } else {
                if t.accepted > 0 || t.calls == 0 {
                    ui.label(
                        RichText::new(format!("{} accepted", fmt_int(t.accepted)))
                            .size(11.0)
                            .color(p.muted),
                    );
                }
                if t.rehearsals > 0 {
                    ui.label(
                        RichText::new(format!(
                            "· {} {}",
                            fmt_int(t.rehearsals),
                            plural(t.rehearsals, "rehearsal", "rehearsals")
                        ))
                        .size(11.0)
                        .color(p.muted),
                    );
                }
            }
            if t.rejected > 0 {
                let lbl = if compact_outcomes {
                    format!("{} ret", compact_tokens(t.rejected))
                } else {
                    format!(
                        "{} {}",
                        fmt_int(t.rejected),
                        plural(t.rejected, "retry", "retries")
                    )
                };
                let tip = if compact_outcomes {
                    format!(
                        "{} {} — Click to inspect rejected / schema-retry calls in the Calls tab",
                        fmt_int(t.rejected),
                        plural(t.rejected, "retry", "retries"),
                    )
                } else {
                    "Click to inspect rejected / schema-retry calls in the Calls tab".to_owned()
                };
                if clickable_semantic_chip(ui, &lbl, p.amber, &tip, p) {
                    ctrl.call_filter = CallFilter::Rejected;
                    ctrl.call_search.clear();
                    ctrl.tab = TrackerTab::Calls;
                }
            }
            if t.provider_failed > 0 {
                let lbl = if compact_outcomes {
                    format!("{} fail", compact_tokens(t.provider_failed))
                } else {
                    format!("{} failed", fmt_int(t.provider_failed))
                };
                let tip = if compact_outcomes {
                    format!(
                        "{} failed — Click to inspect failed / disconnected calls in the Calls tab",
                        fmt_int(t.provider_failed),
                    )
                } else {
                    "Click to inspect failed / disconnected calls in the Calls tab".to_owned()
                };
                if clickable_semantic_chip(ui, &lbl, p.coral, &tip, p) {
                    ctrl.call_filter = CallFilter::Failed;
                    ctrl.call_search.clear();
                    ctrl.tab = TrackerTab::Calls;
                }
            }
            if t.local_acp_pacing > 0 {
                let lbl = if compact_outcomes {
                    format!("{} paced", compact_tokens(t.local_acp_pacing))
                } else {
                    format!("{} paced", fmt_int(t.local_acp_pacing))
                };
                let tip = format!(
                    "{} locally paced ACP {} (concurrency or ToS velocity backoff; not an upstream failure) — click to inspect in Calls",
                    fmt_int(t.local_acp_pacing),
                    plural(t.local_acp_pacing, "call", "calls"),
                );
                if clickable_semantic_chip(ui, &lbl, p.muted, &tip, p) {
                    ctrl.call_filter = CallFilter::All;
                    ctrl.call_search.clear();
                    ctrl.tab = TrackerTab::Calls;
                }
            }
            if t.uncertain_calls > 0 {
                let lbl = if compact_outcomes {
                    format!("{} unc", compact_tokens(t.uncertain_calls))
                } else {
                    format!("{} uncertain", fmt_int(t.uncertain_calls))
                };
                let tip = if compact_outcomes {
                    format!(
                        "{} uncertain — Crash-interrupted Lane C calls — click to inspect in Calls",
                        fmt_int(t.uncertain_calls),
                    )
                } else {
                    "Crash-interrupted Lane C calls — click to inspect in Calls".to_owned()
                };
                if clickable_semantic_chip(ui, &lbl, p.coral, &tip, p) {
                    ctrl.call_filter = CallFilter::All;
                    ctrl.call_search = "uncertain".to_owned();
                    ctrl.tab = TrackerTab::Calls;
                }
            }
            if t.abandoned > 0 {
                if compact_outcomes {
                    ui.label(
                        RichText::new(format!("· {} abnd", compact_tokens(t.abandoned)))
                            .size(11.0)
                            .color(p.muted),
                    )
                    .on_hover_text(format!("{} abandoned", fmt_int(t.abandoned)));
                } else {
                    ui.label(
                        RichText::new(format!("· {} abandoned", fmt_int(t.abandoned)))
                            .size(11.0)
                            .color(p.muted),
                    );
                }
            }
            if t.in_flight > 0 {
                // Compact teal chip (no leading middot) so wrapping onto a second line never
                // starts with an orphaned middot, matching the adjacent ret/fail/unc chips.
                let lbl = if compact_outcomes {
                    format!("{}\u{00A0}live", compact_tokens(t.in_flight))
                } else {
                    format!("{}\u{00A0}live", fmt_int(t.in_flight))
                };
                let tip = format!(
                    "{} live / in-flight calls — click to inspect in Calls",
                    fmt_int(t.in_flight),
                );
                if clickable_semantic_chip(ui, &lbl, p.teal, &tip, p) {
                    ctrl.call_filter = CallFilter::All;
                    ctrl.call_search.clear();
                    ctrl.tab = TrackerTab::Calls;
                }
            }
        });
        })
        .response
        .rect
        .height()
    })
    .inner
}

fn paint_spend_value_bridge_instrument(
    ui: &mut Ui,
    ctrl: &TrackerController,
    r: &TrackerRollup,
    min_h: f32,
    p: theme::Palette,
) -> f32 {
    let t = &r.total;
    let cs = &r.cloud_summary;
    let has_deployed_cloud = !cs.instances.is_empty() && cs.total_instance_cost_usd > 0.0;
    let colab = &r.colab_summary;
    let colab_is_free = colab.plan_monthly_usd.is_some_and(|m| m <= 0.0);
    let colab_slug = ctrl
        .config
        .colab_hosting
        .plan_slug
        .trim()
        .to_ascii_lowercase();
    let colab_is_explicit_payg =
        matches!(colab_slug.as_str(), "payg" | "pay_as_you_go" | "colab_payg");
    let colab_plan_unknown =
        colab.calls > 0 && colab.plan_monthly_usd.is_none() && !colab_is_explicit_payg;
    let colab_zero_api = t.actual_billed_usd <= 1e-9
        && !t.has_unknown_cost()
        && (colab.calls > 0 || r.by_billing.contains_key(&BillingMode::ColabCompute));
    let colab_cu_billed = colab_zero_api
        && t.measured_cost_calls == 0
        && r.subscription_roi.is_empty()
        && !has_deployed_cloud
        && colab.estimated_cu_burned > 0.005;

    let port = &r.subscription_portfolio;
    let (pill_text, pill_tone, footer_text, footer_hover) = if let Some(sub) =
        r.subscription_roi.first()
    {
        let cloud_note = if has_deployed_cloud {
            format!(
                " · Cloud {} ({} net cash)",
                fmt_usd(cs.total_instance_cost_usd),
                fmt_usd(cs.total_net_cash_usd)
            )
        } else {
            String::new()
        };
        let show_multi_portfolio =
            r.subscription_roi.len() > 1 || port.verified_monthly_usd > sub.monthly_usd + 1e-6;
        if show_multi_portfolio {
            let mo_short = fmt_usd_short(port.verified_monthly_usd);
            let m_str = port
                .portfolio_value_multiplier
                .map(|m| format!("{m:.1}× PORTFOLIO ({mo_short}/MO)"))
                .unwrap_or_else(|| format!("PORTFOLIO {mo_short}/MO"));
            let surfaces_n = port
                .active_subscription_surfaces
                .max(r.subscription_roi.len());
            let foot = format!(
                "{} API value across {surfaces_n} active {} ({mo_short}/mo){cloud_note}",
                fmt_usd(port.portfolio_market_equiv_usd),
                plural(surfaces_n as u64, "plan", "plans"),
            );
            let plan_breakdown: Vec<String> = r
                .subscription_roi
                .iter()
                .map(|s| {
                    format!(
                        "{} ({}/mo · {} API value)",
                        s.account_display,
                        fmt_usd_short(s.monthly_usd),
                        fmt_usd(s.market_equiv_usd),
                    )
                })
                .collect();
            let hover = if plan_breakdown.is_empty() {
                foot.clone()
            } else {
                format!("{foot}\nVerified plans: {}", plan_breakdown.join(" · "))
            };
            (m_str, p.purple, foot, hover)
        } else {
            let m_str = sub
                .value_multiplier
                .map(|m| format!("{m:.1}× ON {}/MO", fmt_usd_short(sub.monthly_usd)))
                .unwrap_or_else(|| "OAUTH PLAN".to_owned());
            let foot = format!(
                "{} API value on {} ({}/mo){cloud_note}",
                fmt_usd(sub.market_equiv_usd),
                sub.account_display,
                fmt_usd_short(sub.monthly_usd)
            );
            (m_str, p.purple, foot.clone(), foot)
        }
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
                let cu_minus_api = colab.estimated_cu_cost_usd - colab.hypothetical_api_usd;
                if colab.hypothetical_api_usd > 1e-6 {
                    let pct = (cu_minus_api.abs() / colab.hypothetical_api_usd) * 100.0;
                    if cu_minus_api > 1e-6 {
                        let d = fmt_usd_compact_delta(cu_minus_api);
                        (
                            format!("Est. CU vs API equiv.: +{d} (~{pct:.0}% above API)"),
                            format!(
                                "Est. Colab CU cost ~{} (~{:.2} CU){bal_note} vs {colab_api_equiv} commercial API equiv.: +{d} (~{pct:.0}% above API)",
                                fmt_usd(colab.estimated_cu_cost_usd),
                                colab.estimated_cu_burned,
                            ),
                        )
                    } else if cu_minus_api < -1e-6 {
                        let d = fmt_usd_compact_delta(-cu_minus_api);
                        (
                            format!("Est. CU vs API equiv.: -{d} (~{pct:.0}% below API)"),
                            format!(
                                "Est. Colab CU cost ~{} (~{:.2} CU){bal_note} vs {colab_api_equiv} commercial API equiv.: -{d} (~{pct:.0}% below API)",
                                fmt_usd(colab.estimated_cu_cost_usd),
                                colab.estimated_cu_burned,
                            ),
                        )
                    } else {
                        (
                            "Est. CU vs API equiv.: ~parity".to_owned(),
                            format!(
                                "Est. Colab CU cost ~{} (~{:.2} CU){bal_note} ≈ {colab_api_equiv} commercial API equiv.",
                                fmt_usd(colab.estimated_cu_cost_usd),
                                colab.estimated_cu_burned,
                            ),
                        )
                    }
                } else {
                    (
                        format!(
                            "Est. CU value: ~{} (API equiv. unavailable)",
                            fmt_usd(colab.estimated_cu_cost_usd)
                        ),
                        format!(
                            "Colab ~{:.2} CU (~{}){bal_note}",
                            colab.estimated_cu_burned,
                            fmt_usd(colab.estimated_cu_cost_usd)
                        ),
                    )
                }
            }
        };
        (pill, p.blue, foot, hover)
    } else if port.verified_monthly_usd > 0.0 {
        let mo_short = fmt_usd_short(port.verified_monthly_usd);
        let pill = port
            .portfolio_value_multiplier
            .map(|m| format!("{m:.1}× PORTFOLIO ({mo_short}/MO)"))
            .unwrap_or_else(|| format!("PORTFOLIO {mo_short}/MO"));
        let surfaces_n = port.active_subscription_surfaces.max(1);
        let foot = format!(
            "{} API value across {surfaces_n} active {} ({mo_short}/mo verified)",
            fmt_usd(port.portfolio_market_equiv_usd),
            plural(surfaces_n as u64, "plan", "plans"),
        );
        (pill, p.purple, foot.clone(), foot)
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

    let (provenance_label, provenance_col, provenance_hover): (String, egui::Color32, String) =
        if colab_cu_billed {
            if t.has_unknown_cost() || (t.measured_cost_calls == 0 && colab_plan_unknown) {
                (
                    "Billed USD: unknown".to_owned(),
                    p.ink_on(p.amber, p.panel),
                    format!(
                        "No direct USD API charge was reported and your Colab plan tier is unconfigured (ref CU value ~{}). Pick your Colab tier in Economics → Cloud & Credits.",
                        fmt_usd(colab.estimated_cu_cost_usd),
                    ),
                )
            } else if colab_is_free {
                (
                    "Colab Free ($0 plan)".to_owned(),
                    p.ink_on(p.green, p.panel),
                    "Google Colab Free tier ($0/mo plan; no direct USD API charge).".to_owned(),
                )
            } else if let Some(m) = colab.plan_monthly_usd.filter(|&v| v > 0.0) {
                let s = format!("Colab plan ({}/mo)", fmt_usd_short(m));
                (s.clone(), p.muted, s)
            } else if colab.estimated_cu_cost_usd > 0.0001 {
                let s = format!("Colab PAYG (~{} est.)", fmt_usd_short(colab.estimated_cu_cost_usd));
                (s.clone(), p.muted, s)
            } else {
                let s = "Colab compute".to_owned();
                (s.clone(), p.muted, s)
            }
        } else if t.has_measured_spend() || t.has_estimated_spend() || t.has_unknown_cost() {
            let s = t.billed_provenance_label().to_owned();
            (s.clone(), p.muted, s)
        } else if r.by_billing.contains_key(&BillingMode::SubscriptionOAuth)
            || !r.subscription_roi.is_empty()
        {
            let s = "OAuth plan / unreported".to_owned();
            (s.clone(), p.muted, s)
        } else if colab_zero_api {
            if colab_is_free {
                let s = "No direct USD API · Colab Free".to_owned();
                (s.clone(), p.ink_on(p.green, p.panel), s)
            } else if let Some(m) = colab.plan_monthly_usd.filter(|&v| v > 0.0) {
                let s = format!("No direct USD API · Colab ({}/mo plan)", fmt_usd_short(m));
                (s.clone(), p.muted, s)
            } else {
                let s = "Billed USD: unknown · Colab CU".to_owned();
                (s.clone(), p.ink_on(p.amber, p.panel), s)
            }
        } else {
            let s = t.billed_provenance_label().to_owned();
            (s.clone(), p.muted, s)
        };

    show_instrument_card(ui, p, Some(pill_tone), |ui| {
        ui.set_min_height(min_h);
        ui.vertical(|ui| {
            ui.set_width(ui.available_width());
            egui::Sides::new().shrink_left().truncate().show(
            ui,
            |ui| {
                ui.add(
                    egui::Label::new(design::caption("BILLED · MARKET EQUIV.", p.muted))
                        .truncate(),
                );
            },
            |ui| {
                badge(ui, &pill_text, pill_tone, p);
            },
        );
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
                } else if t.calls == 0 {
                    ("—".to_owned(), p.ink_on(p.muted, p.panel))
                } else {
                    ("unknown".to_owned(), p.ink_on(p.amber, p.panel))
                };
                let billed_tip_val = if colab_cu_billed {
                    format!("No direct USD API calls · ~{:.2} CU", colab.estimated_cu_burned)
                } else if !t.has_unknown_cost()
                    && t.actual_billed_usd <= 1e-9
                    && t.measured_cost_calls == 0
                {
                    if has_plan_or_self_hosted {
                        "Unbilled / plan".to_owned()
                    } else if t.calls == 0 {
                        "No calls yet".to_owned()
                    } else {
                        "unknown (no provider USD cost reported)".to_owned()
                    }
                } else {
                    fmt_billed_usd(t.actual_billed_usd, t.unreported_cost_calls)
                };
                let billed_detail = if t.measured_cost_calls > 0 || t.estimated_billed_usd > 1e-9 {
                    format!(
                        " (measured {} across {} {}, est. {})",
                        fmt_usd(t.measured_billed_usd),
                        t.measured_cost_calls,
                        plural(t.measured_cost_calls, "call", "calls"),
                        fmt_usd(t.estimated_billed_usd),
                    )
                } else {
                    String::new()
                };
                ui.label(design::semibold(billed_headline, 23.0_f32).color(billed_col))
                    .on_hover_ui(|ui| {
                        let mut tip = format!("Direct API spend: {billed_tip_val}{billed_detail}");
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
                let prov_rt = if colab_cu_billed && provenance_label == "Billed USD: unknown" {
                    RichText::new(&provenance_label)
                        .monospace()
                        .size(11.0)
                        .color(provenance_col)
                } else {
                    RichText::new(&provenance_label)
                        .size(11.0)
                        .color(provenance_col)
                };
                ui.add(egui::Label::new(prov_rt).truncate())
                    .on_hover_text(&provenance_hover);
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
        })
        .response
        .rect
        .height()
    })
    .inner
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
            if r.subscription_portfolio.verified_monthly_usd > 0.0
                || r.subscription_portfolio.active_subscription_surfaces > 0
            {
                ui.label(
                    RichText::new("No direct API calls recorded yet.")
                        .size(11.0)
                        .color(p.muted),
                );
                ui.add_space(4.0);
            } else {
                ui.label(RichText::new("No calls recorded yet.").color(p.muted));
                return;
            }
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
                            "No direct USD API calls · ~{:.2} CU | Est. API equiv. {}",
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
                                BillingMode::PayPerToken => "Billed USD: unknown".to_owned(),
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
                            "{billed_summary} | Est. API equiv. {}",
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
        let port = &r.subscription_portfolio;
        if let Some(sub) = r.subscription_roi.first() {
            let show_multi_portfolio =
                r.subscription_roi.len() > 1 || port.verified_monthly_usd > sub.monthly_usd + 1e-6;
            if show_multi_portfolio {
                let m_txt = port
                    .portfolio_value_multiplier
                    .map(|m| format!("{m:.1}× portfolio value"))
                    .unwrap_or_else(|| "active".to_owned());
                let surfaces_n = port
                    .active_subscription_surfaces
                    .max(r.subscription_roi.len());
                ui.label(
                    RichText::new(format!(
                        "Subscription portfolio ({surfaces_n} active {} · {}/mo verified): {} API equiv. · {m_txt}",
                        plural(surfaces_n as u64, "surface", "surfaces"),
                        fmt_usd_short(port.verified_monthly_usd),
                        fmt_usd(port.portfolio_market_equiv_usd),
                    ))
                    .size(11.0)
                    .color(p.ink_on(p.purple, p.panel)),
                );
            } else {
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
        } else if port.verified_monthly_usd > 0.0 {
            let m_txt = port
                .portfolio_value_multiplier
                .map(|m| format!(" · {m:.1}× portfolio value"))
                .unwrap_or_default();
            ui.label(
                RichText::new(format!(
                    "Subscription portfolio ({} active {} · {}/mo verified){m_txt}",
                    port.active_subscription_surfaces,
                    plural(
                        port.active_subscription_surfaces as u64,
                        "surface",
                        "surfaces"
                    ),
                    fmt_usd_short(port.verified_monthly_usd),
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
