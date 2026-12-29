//! Tab 2: Accounts & Purposes Ledger.

use super::{
    breakdown::hover_row,
    fmt::{
        badge, billing_color, clip_str, colab_cu_balance_tone, fmt_cache_pct,
        fmt_market_equiv_usd, fmt_raw_bytes_summary, fmt_row_billed, fmt_tokens_with_unknown,
        format_call_subcounts, is_colab_disconnect_call, mini_metric_bar,
        normalize_colab_hw_label, plural, section_card, show_section_card,
    },
    fmt_int, fmt_usd, fmt_usd_short,
};
use super::super::{
    pricing::{now_unix, BillingMode},
    store::{
        fabric_surface_display_name, fmt_fabric_remaining, fmt_relative_age, fmt_span,
        fmt_utc_datetime, is_subscription_surface, AccountRow, EnrolledSubscriptionSummary,
        TrackerRollup, TrackerScope,
    },
    TrackerController, TrackerTab,
};
use crate::desktop::{design, theme};
use eframe::egui::{self, Align, CornerRadius, Layout, RichText, Stroke, Ui};
use std::{collections::BTreeSet, path::PathBuf};

fn account_surface_kind(acct: &AccountRow) -> Option<ai_personas::fabric::PoolSurfaceKind> {
    use ai_personas::fabric::PoolSurfaceKind;
    let low = acct.provider_label.trim().to_ascii_lowercase();
    if low.contains("antigravity") || low.contains("agy") {
        Some(PoolSurfaceKind::Antigravity)
    } else if low.contains("gemini cli")
        || low.contains("gemini_cli")
        || low.contains("gemini-cli")
    {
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
    } else if low.contains("colab") || acct.billing_mode == BillingMode::ColabCompute {
        Some(PoolSurfaceKind::ColabCu)
    } else {
        None
    }
}

fn clean_enrolled_plan_label(raw: &str) -> Option<String> {
    let norm = raw.trim().to_ascii_lowercase();
    if matches!(
        norm.as_str(),
        "" | "consumer_plan"
            | "paid_api_zero_retention"
            | "self_hosted_private"
            | "unknown"
            | "auto"
            | "colab_cli"
    ) {
        return None;
    }
    Some(
        raw.split(['_', '-'])
            .filter(|w| !w.is_empty())
            .map(|w| {
                let mut chars = w.chars();
                match chars.next() {
                    Some(first) => format!(
                        "{}{}",
                        first.to_ascii_uppercase(),
                        chars.as_str().to_ascii_lowercase()
                    ),
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn show_fabric_subscription_portfolio_card(
    ui: &mut Ui,
    r: &TrackerRollup,
    now: u64,
    p: theme::Palette,
) -> bool {
    use ai_personas::fabric::{PoolSurfaceKind, SurfaceSafetySnapshot};

    let represented_surfaces: BTreeSet<PoolSurfaceKind> = r
        .accounts
        .iter()
        .filter_map(|acct| {
            super::match_fabric_surface(&r.fabric_surfaces, &acct.provider_label, acct.billing_mode)
                .map(|s| s.surface)
                .or_else(|| account_surface_kind(acct))
        })
        .collect();

    const ORDERED_SURFACES: [PoolSurfaceKind; 8] = [
        PoolSurfaceKind::GeminiWebTasks,
        PoolSurfaceKind::Antigravity,
        PoolSurfaceKind::OpenCode,
        PoolSurfaceKind::GeminiCli,
        PoolSurfaceKind::CodexAcp,
        PoolSurfaceKind::ClaudeSubscription,
        PoolSurfaceKind::ColabCu,
        PoolSurfaceKind::ChatgptCodexResponses,
    ];

    type UnobservedSurfaceRow<'a> = (
        PoolSurfaceKind,
        Option<&'a EnrolledSubscriptionSummary>,
        Option<&'a SurfaceSafetySnapshot>,
        (u64, u64),
    );
    let mut rows: Vec<UnobservedSurfaceRow<'_>> = Vec::new();

    for kind in ORDERED_SURFACES {
        if !is_subscription_surface(kind) || represented_surfaces.contains(&kind) {
            continue;
        }
        let slug = kind.surface_slug();
        let enrolled_match = r
            .enrolled_subscriptions
            .iter()
            .find(|s| s.surface == kind && s.enabled)
            .or_else(|| r.enrolled_subscriptions.iter().find(|s| s.surface == kind));
        let safety_match = r.fabric_surfaces.iter().find(|s| s.surface == kind);
        let delegated = r.delegated_by_surface.get(slug).copied().unwrap_or((0, 0));

        let is_active_or_enrolled = enrolled_match.is_some_and(|e| e.enabled)
            || safety_match.is_some_and(|s| {
                !s.explicitly_disabled || s.active_inflight > 0 || s.used_last_day > 0
            })
            || delegated.0 > 0
            || (kind == PoolSurfaceKind::GeminiWebTasks
                && r.browser_budget.as_ref().is_some_and(|b| {
                    b.hourly_used > 0
                        || b.daily_used > 0
                        || b.breaker_until_unix.is_some_and(|ts| ts > now)
                        || r.browser_plan_tier.is_some()
                        || r.browser_budget_preset.is_some()
                }))
            || (kind == PoolSurfaceKind::ColabCu && r.colab_summary.live_balance_cu.is_some());

        if is_active_or_enrolled {
            rows.push((kind, enrolled_match, safety_match, delegated));
        }
    }

    let browser_pair = super::fmt_browser_tier_preset_pair(
        r.browser_plan_tier.as_deref(),
        r.browser_budget_preset.as_deref(),
    );
    let port = &r.subscription_portfolio;
    let should_show = !rows.is_empty()
        || port.verified_monthly_usd > 0.0
        || r.fabric_routing_strategy.is_some()
        || browser_pair.is_some()
        || r.browser_budget
            .as_ref()
            .is_some_and(|b| b.hourly_used > 0 || b.daily_used > 0);
    if !should_show {
        return false;
    }

    show_section_card(ui, p, Some(p.purple), |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
            ui.label(
                design::semibold("Subscription Portfolio & Fabric Surfaces", 15.0_f32)
                    .color(p.text),
            );
            if port.active_subscription_surfaces > 0 {
                badge(
                    ui,
                    &format!(
                        "{} active {}",
                        port.active_subscription_surfaces,
                        plural(
                            port.active_subscription_surfaces as u64,
                            "surface",
                            "surfaces"
                        )
                    ),
                    p.teal,
                    p,
                );
            }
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
                badge(ui, &format!("Route: {strat_lbl}"), strat_tone, p)
                    .on_hover_text("Active Fabric routing strategy persisted in fabric.sqlite.");
            }
            if let Some(pair) = &browser_pair {
                let br_ctx =
                    super::fabric_tooltip_ctx(r, PoolSurfaceKind::GeminiWebTasks.surface_slug());
                badge(ui, &format!("Browser: {pair}"), p.purple, p)
                    .on_hover_text(super::browser_profile_tooltip(&br_ctx, now));
            }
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
                let port_tip = format!(
                    "Verified monthly subscription spend: {}/mo\nCommercial API market equivalent in scope: {}\nUnpriced plans are excluded (never fabricated).",
                    fmt_usd(port.verified_monthly_usd),
                    fmt_usd(port.portfolio_market_equiv_usd),
                );
                badge(ui, &port_lbl, p.purple, p).on_hover_text(port_tip);
            }
        });

        if !rows.is_empty() {
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "Active/enrolled Fabric subscription surfaces & workcell safety envelopes not already listed as direct API account rows below.",
                )
                .size(11.0)
                .color(p.muted),
            );
            ui.add_space(6.0);

            for (idx, (kind, enrolled_opt, safety_opt, delegated)) in rows.iter().enumerate() {
                if idx > 0 {
                    ui.add_space(4.0);
                }
                egui::Frame::new()
                    .fill(p.field)
                    .stroke(Stroke::new(0.75_f32, p.hairline))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                            let name = fabric_surface_display_name(*kind);
                            let name_resp =
                                ui.label(design::semibold(name, 12.5_f32).color(p.text));
                            if let Some(sub) = enrolled_opt {
                                let mut sub_tip = format!("{} ({})", sub.label, sub.vendor);
                                if !sub.account_hint.trim().is_empty() {
                                    sub_tip.push_str(&format!("\nAccount: {}", sub.account_hint));
                                }
                                name_resp.on_hover_text(sub_tip);
                            }

                            if let Some(sub) = enrolled_opt {
                                let clean_plan = sub
                                    .plan_slug
                                    .as_deref()
                                    .and_then(clean_enrolled_plan_label);
                                match (clean_plan, sub.monthly_list_usd) {
                                    (Some(pl), Some(m)) => {
                                        badge(
                                            ui,
                                            &format!("{pl} ({}/mo)", fmt_usd_short(m)),
                                            p.purple,
                                            p,
                                        );
                                    }
                                    (None, Some(m)) => {
                                        badge(
                                            ui,
                                            &format!("{}/mo", fmt_usd_short(m)),
                                            p.purple,
                                            p,
                                        );
                                    }
                                    (Some(pl), None) => {
                                        badge(ui, &pl, p.teal, p);
                                    }
                                    (None, None) => {}
                                }
                                let hint_clean = sub.account_hint.trim();
                                if !hint_clean.is_empty()
                                    && !matches!(
                                        hint_clean.to_ascii_lowercase().as_str(),
                                        "local" | "default" | "auto"
                                    )
                                {
                                    badge(ui, &clip_str(hint_clean, 24), p.muted, p)
                                        .on_hover_text(format!("Enrolled pool hint: {hint_clean}"));
                                }
                                if let Some(model) = sub
                                    .default_model
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    badge(ui, &clip_str(model, 28), p.muted, p)
                                        .on_hover_text(format!("Default model: {model}"));
                                }
                            }

                            if *kind == PoolSurfaceKind::ColabCu {
                                let rem_opt = safety_opt
                                    .and_then(|s| s.remaining_units)
                                    .filter(|v| v.is_finite())
                                    .or_else(|| {
                                        r.colab_summary
                                            .live_balance_cu
                                            .filter(|v| v.is_finite())
                                    });
                                let inc_opt = safety_opt
                                    .and_then(|s| s.total_units)
                                    .filter(|v| v.is_finite() && *v > 0.0)
                                    .or_else(|| {
                                        r.colab_summary
                                            .included_monthly_cu
                                            .filter(|v| v.is_finite() && *v > 0.0)
                                    })
                                    .or_else(|| enrolled_opt.and_then(|s| s.included_units));
                                let is_free = r
                                    .colab_summary
                                    .plan_monthly_usd
                                    .is_some_and(|m| m <= 0.0);
                                if let Some(rem) = rem_opt {
                                    let cu_txt = match inc_opt {
                                        Some(inc) => format!("{rem:.0}/{inc:.0} CU"),
                                        None => format!("{rem:.1} CU left"),
                                    };
                                    badge(ui, &cu_txt, colab_cu_balance_tone(rem, is_free, p), p)
                                        .on_hover_text("Live Google Colab Compute Units balance.");
                                } else if let Some(inc) = inc_opt {
                                    badge(ui, &format!("{inc:.0} CU incl."), p.blue, p);
                                }
                            } else if let Some(inc) = enrolled_opt.and_then(|s| s.included_units) {
                                badge(ui, &format!("{inc:.0} units"), p.muted, p);
                            }

                            if let Some(snap) = safety_opt {
                                let tip_ctx = super::fabric_tooltip_ctx(r, &snap.surface_slug);
                                super::paint_surface_safety_badges(ui, snap, &tip_ctx, p);
                            } else if *kind == PoolSurfaceKind::GeminiWebTasks {
                                if let Some(b) = r.browser_budget.as_ref() {
                                    let br_ctx = super::fabric_tooltip_ctx(
                                        r,
                                        PoolSurfaceKind::GeminiWebTasks.surface_slug(),
                                    );
                                    let tip = super::browser_profile_tooltip(&br_ctx, now);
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
                                    badge(
                                        ui,
                                        &format!(
                                            "{}/{}h · {}/{}d",
                                            b.hourly_used, b.hourly_cap, b.daily_used, b.daily_cap
                                        ),
                                        tone,
                                        p,
                                    )
                                    .on_hover_text(&tip);
                                    if let Some(pair) = &browser_pair {
                                        badge(ui, pair, p.purple, p).on_hover_text(&tip);
                                    }
                                    if let Some(br_ts) =
                                        b.breaker_until_unix.filter(|&ts| ts > now)
                                    {
                                        badge(
                                            ui,
                                            &format!(
                                                "BREAKER · {}",
                                                fmt_fabric_remaining(br_ts.saturating_sub(now))
                                            ),
                                            p.coral,
                                            p,
                                        )
                                        .on_hover_text(&tip);
                                    }
                                }
                            }

                            if delegated.0 > 0 {
                                let wc_lbl = if delegated.1 > 0 {
                                    format!(
                                        "{} {} ({} active)",
                                        delegated.0,
                                        plural(delegated.0, "workcell", "workcells"),
                                        delegated.1,
                                    )
                                } else {
                                    format!(
                                        "{} {}",
                                        delegated.0,
                                        plural(delegated.0, "workcell", "workcells"),
                                    )
                                };
                                badge(
                                    ui,
                                    &wc_lbl,
                                    if delegated.1 > 0 { p.teal } else { p.muted },
                                    p,
                                )
                                .on_hover_text(format!(
                                    "Delegated workcells routed to {name} in scope: {} total ({} active)",
                                    delegated.0, delegated.1
                                ));
                            }
                        });
                    });
            }
        }
    });
    true
}

pub(super) fn show_accounts_and_purposes_tab(
    ui: &mut Ui,
    ctrl: &mut TrackerController,
    r: &TrackerRollup,
    p: theme::Palette,
) {
    let now = now_unix();
    let mut config_changed = false;

    ui.label(
        RichText::new(
            "Every distinct API key or OAuth account detected across your studios, when it was used, which models it ran, and every concrete purpose/task it served. Give any account a friendly name to track personal vs. team/work credentials cleanly.",
        )
        .size(11.5)
        .color(p.muted),
    );
    ui.add_space(8.0);

    let showed_fabric_portfolio = show_fabric_subscription_portfolio_card(ui, r, now, p);
    if showed_fabric_portfolio {
        ui.add_space(8.0);
    }

    if r.accounts.is_empty() {
        if !showed_fabric_portfolio {
            design::state_card(
                ui,
                design::StateKind::Empty,
                "No accounts observed",
                "No API keys, OAuth accounts, or local endpoints have logged invocations in this scope and time window.",
                |_| {},
            );
        }
        return;
    }

    let mut select_account_filter: Option<String> = None;
    let mut select_task_scope: Option<(PathBuf, String)> = None;

    for acct in &r.accounts {
        let tone = billing_color(acct.billing_mode, p);
        let is_filtered = ctrl.filter_account.as_deref() == Some(acct.account_key.as_str());
        let latest_is_colab_dc = acct.quota_blocked_now
            && (r
                .recent_calls
                .iter()
                .find(|ec| ec.raw.account_key == acct.account_key)
                .is_some_and(|ec| {
                    ec.raw.state == "provider_failed" && is_colab_disconnect_call(&ec.raw)
                })
                || (acct.metrics.colab_disconnects > 0
                    && acct.metrics.rate_limited_429 == 0
                    && acct.metrics.quota_hits == 0));
        let is_true_quota_block = acct.quota_blocked_now && !latest_is_colab_dc;
        let card_accent = if is_true_quota_block {
            Some(p.coral)
        } else if latest_is_colab_dc {
            Some(p.amber)
        } else if is_filtered {
            Some(p.accent)
        } else {
            Some(tone)
        };
        let card_resp = section_card(p)
            .stroke(Stroke::new(
                if is_filtered { 1.3_f32 } else { 1.0_f32 },
                if is_true_quota_block {
                    p.coral.gamma_multiply(0.65)
                } else if latest_is_colab_dc {
                    p.amber.gamma_multiply(0.60)
                } else if is_filtered {
                    p.accent
                } else {
                    p.border
                },
            ))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                egui::Sides::new().shrink_left().show(
                    ui,
                    |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(8.0, 4.0);
                            badge(ui, acct.billing_mode.short_badge(), tone, p);
                            ui.label(design::semibold(&acct.display_name, 15.0_f32).color(p.text));
                            badge(ui, &format!("acct:{}", acct.short_hash), p.muted, p)
                                .on_hover_text(
                                    "Safe one-way credential fingerprint (never stores raw API keys or tokens).",
                                );
                            if let Some(sk) = &acct.safe_key_label {
                                if !acct.display_name.contains(sk.as_str()) {
                                    badge(ui, sk, p.teal, p);
                                }
                            }
                        });
                    },
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let filter_lbl = if is_filtered {
                            "Clear filter"
                        } else {
                            "Filter Observatory →"
                        };
                        if theme::tinted_btn(ui, filter_lbl, p.accent).clicked() {
                            select_account_filter = Some(acct.account_key.clone());
                        }
                        if theme::ghost_btn(ui, "Rename").clicked() {
                            ctrl.renaming_account = Some(acct.account_key.clone());
                            ctrl.rename_account_buf = acct.display_name.clone();
                        }
                    },
                );

                let matched_safety = super::match_fabric_surface(
                    &r.fabric_surfaces,
                    &acct.provider_label,
                    acct.billing_mode,
                );
                let matched_surface_slug = matched_safety
                    .map(|s| s.surface_slug.as_str())
                    .or_else(|| account_surface_kind(acct).map(|k| k.surface_slug()));
                let delegated_counts = matched_surface_slug
                    .and_then(|slug| r.delegated_by_surface.get(slug).copied())
                    .filter(|&(total, _)| total > 0);
                let has_meta_pills = acct.verified_plan_label.is_some()
                    || acct.verified_remaining_cu.is_some()
                    || !acct.colab_accelerators.is_empty()
                    || matched_safety.is_some()
                    || delegated_counts.is_some()
                    || is_true_quota_block
                    || latest_is_colab_dc
                    || acct.metrics.colab_disconnects > 0;
                if has_meta_pills {
                    ui.add_space(5.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                        if let Some(plan_lbl) = &acct.verified_plan_label {
                            let price_tag = match acct.verified_monthly_usd {
                                Some(m) if m > 0.0 => format!(" ({}/mo)", fmt_usd_short(m)),
                                Some(_) => " ($0)".to_owned(),
                                None => String::new(),
                            };
                            let plan_tone = match acct.verified_monthly_usd {
                                Some(m) if m > 0.0 => p.purple,
                                Some(_) => p.green,
                                None => p.teal,
                            };
                            badge(ui, &format!("{plan_lbl}{price_tag}"), plan_tone, p).on_hover_ui(
                                |ui| {
                                    let tip = if acct.billing_mode == BillingMode::ColabCompute
                                        && ctrl.config.colab_hosting.has_explicit_plan()
                                    {
                                        match (&acct.verified_source, acct.verified_at_unix) {
                                            (Some(src), Some(ts)) => format!(
                                                "Selected Colab plan tier · live balance via {src} on {}",
                                                fmt_utc_datetime(ts)
                                            ),
                                            (Some(src), None) => format!(
                                                "Selected Colab plan tier · live balance via {src}"
                                            ),
                                            _ => "Selected Colab plan tier (configured in Economics → Cloud & Credits)"
                                                .to_owned(),
                                        }
                                    } else {
                                        match (&acct.verified_source, acct.verified_at_unix) {
                                            (Some(src), Some(ts)) => {
                                                format!(
                                                    "Verified live via {src} on {}",
                                                    fmt_utc_datetime(ts)
                                                )
                                            }
                                            (Some(src), None) => {
                                                format!("Verified live via {src}")
                                            }
                                            _ => "Live retrieved account plan".to_owned(),
                                        }
                                    };
                                    ui.label(tip);
                                },
                            );
                        }
                        if let Some(rem_cu) = acct.verified_remaining_cu {
                            let cu_txt = match acct.verified_included_cu.filter(|&v| v > 0.0) {
                                Some(inc) => format!("{rem_cu:.1}/{inc:.0} CU left"),
                                None => format!("{rem_cu:.1} CU left"),
                            };
                            let is_free_plan = acct.verified_monthly_usd.is_some_and(|m| m <= 0.0);
                            let cu_tone = colab_cu_balance_tone(rem_cu, is_free_plan, p);
                            badge(ui, &cu_txt, cu_tone, p).on_hover_text(
                                "Live remaining Google Colab Compute Units balance.",
                            );
                        }
                        for hw_lbl in &acct.colab_accelerators {
                            let clean_hw = normalize_colab_hw_label(hw_lbl);
                            badge(ui, &clean_hw, p.teal, p).on_hover_text(
                                "Observed remote Google Colab accelerator hardware.",
                            );
                        }
                        if is_true_quota_block {
                            badge(ui, "QUOTA BLOCKED NOW", p.coral, p);
                        } else if latest_is_colab_dc {
                            badge(ui, "502 DISCONNECT", p.amber, p).on_hover_text(
                                "Google Colab runtime/bridge disconnect (HTTP 502) — not a 429 rate limit.",
                            );
                        } else if acct.metrics.colab_disconnects > 0 {
                            badge(
                                ui,
                                &format!(
                                    "{} {}",
                                    acct.metrics.colab_disconnects,
                                    plural(
                                        acct.metrics.colab_disconnects,
                                        "502 disconnect",
                                        "502 disconnects",
                                    ),
                                ),
                                p.amber,
                                p,
                            )
                            .on_hover_text(
                                "Google Colab runtime/bridge disconnect (HTTP 502) — not a 429 rate limit.",
                            );
                        }
                        if let Some(snap) = matched_safety {
                            let tip_ctx = super::fabric_tooltip_ctx(r, &snap.surface_slug);
                            super::paint_surface_safety_badges(ui, snap, &tip_ctx, p);
                        }
                        if let Some((total, active)) = delegated_counts {
                            let wc_lbl = if active > 0 {
                                format!(
                                    "{total} {} ({active} active)",
                                    plural(total, "workcell", "workcells"),
                                )
                            } else {
                                format!("{total} {}", plural(total, "workcell", "workcells"))
                            };
                            badge(
                                ui,
                                &wc_lbl,
                                if active > 0 { p.teal } else { p.muted },
                                p,
                            )
                            .on_hover_text(format!(
                                "Delegated workcells routed to this surface in scope: {total} total ({active} active)"
                            ));
                        }
                    });
                }

                // Inline nickname editor for this account
                if ctrl.renaming_account.as_deref() == Some(acct.account_key.as_str()) {
                    ui.add_space(6.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("Account nickname:").size(11.0).color(p.muted));
                        ui.add(
                            egui::TextEdit::singleline(&mut ctrl.rename_account_buf)
                                .hint_text("e.g. Personal Free Key, Work ChatGPT Plus…")
                                .desired_width(240.0),
                        );
                        if theme::primary_btn(ui, "Save name").clicked() {
                            let clean = ctrl.rename_account_buf.trim().to_owned();
                            if clean.is_empty() {
                                ctrl.config.account_nicknames.remove(&acct.account_key);
                            } else {
                                ctrl.config
                                    .account_nicknames
                                    .insert(acct.account_key.clone(), clean);
                            }
                            ctrl.renaming_account = None;
                            config_changed = true;
                        }
                        if theme::ghost_btn(ui, "Cancel").clicked() {
                            ctrl.renaming_account = None;
                        }
                    });
                }

                ui.add_space(5.0);
                // When & Volumes summary line
                let cache_str = format!("{} cache", fmt_cache_pct(acct.metrics.cache_hit_ratio()));
                let acct_billed_str = if acct.metrics.calls > 0
                    && acct.billing_mode == BillingMode::ColabCompute
                    && acct.metrics.actual_billed_usd <= 1e-9
                    && acct.metrics.measured_cost_calls == 0
                    && !acct.metrics.has_unknown_cost()
                    && acct.colab_estimated_cu_burned > 0.005
                {
                    format!(
                        "No direct USD API · ~{:.2} CU",
                        acct.colab_estimated_cu_burned,
                    )
                } else {
                    fmt_row_billed(&acct.metrics, Some(acct.billing_mode), "Est. API")
                };
                let acct_calls_str = if acct.metrics.abandoned > 0
                    || acct.metrics.uncertain_calls > 0
                    || acct.metrics.rehearsals > 0
                    || acct.metrics.provider_failed > 0
                    || acct.metrics.rejected > 0
                    || acct.metrics.in_flight > 0
                {
                    format!(
                        "{} {} ({})",
                        fmt_int(acct.metrics.calls),
                        plural(acct.metrics.calls, "call", "calls"),
                        format_call_subcounts(&acct.metrics, true),
                    )
                } else {
                    format!(
                        "{} {}",
                        fmt_int(acct.metrics.calls),
                        plural(acct.metrics.calls, "call", "calls"),
                    )
                };
                let acct_bytes_part = fmt_raw_bytes_summary(&acct.metrics)
                    .map(|b| format!(" · {b}"))
                    .unwrap_or_default();
                let acct_cost_tone = if acct.metrics.has_unknown_cost() {
                    p.amber
                } else {
                    tone
                };
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    ui.label(
                        RichText::new(format!(
                            "WHEN USED: {}  (last {})",
                            fmt_span(acct.first_used_unix, acct.last_used_unix),
                            fmt_relative_age(acct.last_used_unix, now)
                        ))
                        .monospace()
                        .size(11.0)
                        .color(p.text),
                    );
                    ui.label(
                        RichText::new(format!(
                            "{acct_calls_str} · {} tok{acct_bytes_part} · {cache_str} · {acct_billed_str} · Market {}",
                            fmt_tokens_with_unknown(
                                acct.metrics.total_tokens,
                                acct.metrics.unreported_token_calls,
                            ),
                            fmt_market_equiv_usd(
                                acct.metrics.market_equiv_usd,
                                acct.metrics.total_tokens,
                                acct.metrics.unreported_token_calls,
                            ),
                        ))
                        .monospace()
                        .size(11.0)
                        .color(p.ink_on(acct_cost_tone, p.panel)),
                    );
                });

                ui.add_space(3.0);
                ui.label(
                    RichText::new(format!("Models run on this account: {}", acct.models.join(", ")))
                        .size(11.0)
                        .color(p.muted),
                );
                if let Some(err) = &acct.last_error {
                    ui.add_space(3.0);
                    let err_tone = if latest_is_colab_dc { p.amber } else { p.coral };
                    ui.label(
                        RichText::new(format!("Latest provider error: {}", clip_str(err, 140)))
                            .monospace()
                            .size(11.0)
                            .color(p.ink_on(err_tone, p.panel)),
                    );
                }

                ui.add_space(8.0);
                ui.label(design::caption(
                    &format!(
                        "PURPOSES / TASKS SERVED BY THIS ACCOUNT ({})",
                        acct.purposes.len()
                    ),
                    p.muted,
                ));
                ui.add_space(4.0);

                let max_p_tok = acct
                    .purposes
                    .iter()
                    .map(|x| x.metrics.total_tokens)
                    .max()
                    .unwrap_or(1)
                    .max(1);
                for (p_idx, purp) in acct.purposes.iter().enumerate() {
                    if p_idx > 0 {
                        ui.add_space(5.0);
                    }
                    let row_resp = hover_row(
                        ui,
                        (
                            "acct-purp-hov",
                            &acct.account_key,
                            p_idx,
                            &purp.workspace_dir,
                            &purp.work_id,
                        ),
                        7,
                        false,
                        "Click to inspect this exact task in Observatory",
                        p,
                        |ui| {
                            let purp_right_text = format!(
                                "{} · {} · Market {}",
                                fmt_tokens_with_unknown(
                                    purp.metrics.total_tokens,
                                    purp.metrics.unreported_token_calls,
                                ),
                                fmt_row_billed(&purp.metrics, Some(acct.billing_mode), "Est."),
                                fmt_market_equiv_usd(
                                    purp.metrics.market_equiv_usd,
                                    purp.metrics.total_tokens,
                                    purp.metrics.unreported_token_calls,
                                ),
                            );
                            let purp_right_tone = if purp.metrics.has_unknown_cost() {
                                p.amber
                            } else {
                                p.accent
                            };
                            if ui.available_width() >= 640.0 {
                                ui.horizontal(|ui| {
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        ui.label(
                                            RichText::new(&purp_right_text)
                                                .monospace()
                                                .size(11.0)
                                                .color(p.ink_on(purp_right_tone, p.field)),
                                        );
                                        ui.add_space(8.0);
                                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                            ui.add(
                                                egui::Label::new(
                                                    design::semibold(&purp.work_title, 12.0_f32)
                                                        .color(p.text),
                                                )
                                                .truncate(),
                                            )
                                            .on_hover_text(&purp.work_title);
                                        });
                                    });
                                });
                            } else {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        design::semibold(&purp.work_title, 12.0_f32).color(p.text),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        ui.label(
                                            RichText::new(&purp_right_text)
                                                .monospace()
                                                .size(11.0)
                                                .color(p.ink_on(purp_right_tone, p.field)),
                                        );
                                    });
                                });
                            }
                            ui.add_space(3.0);
                            let purp_calls_str = if purp.metrics.abandoned > 0
                                || purp.metrics.uncertain_calls > 0
                                || purp.metrics.rehearsals > 0
                                || purp.metrics.provider_failed > 0
                                || purp.metrics.rejected > 0
                                || purp.metrics.in_flight > 0
                            {
                                format!(
                                    "{} {} ({})",
                                    fmt_int(purp.metrics.calls),
                                    plural(purp.metrics.calls, "call", "calls"),
                                    format_call_subcounts(&purp.metrics, true),
                                )
                            } else {
                                format!(
                                    "{} {}",
                                    fmt_int(purp.metrics.calls),
                                    plural(purp.metrics.calls, "call", "calls"),
                                )
                            };
                            let purp_bytes_part = fmt_raw_bytes_summary(&purp.metrics)
                                .map(|b| format!("  ·  {b}"))
                                .unwrap_or_default();
                            mini_metric_bar(
                                ui,
                                purp.metrics.total_tokens,
                                max_p_tok,
                                purp.metrics.cache_hit_ratio(),
                                &format!(
                                    "When: {}  ·  Studio: {}  ·  {purp_calls_str}  ·  {} cache{purp_bytes_part}",
                                    fmt_span(purp.first_unix, purp.last_unix),
                                    purp.workspace_name,
                                    fmt_cache_pct(purp.metrics.cache_hit_ratio()),
                                ),
                                p,
                            );
                        },
                    );
                    if row_resp.clicked() {
                        select_task_scope = Some((purp.workspace_dir.clone(), purp.work_id.clone()));
                    }
                }
            });
        design::specimen_card_chrome(
            ui.painter(),
            card_resp.response.rect,
            10.0,
            card_accent,
            p,
            p.dark,
        );
        ui.add_space(8.0);
    }

    if config_changed {
        ctrl.save_config();
        ctrl.recompute();
    }
    if let Some(ak) = select_account_filter {
        if ctrl.filter_account.as_deref() == Some(ak.as_str()) {
            ctrl.filter_account = None;
        } else {
            ctrl.filter_account = Some(ak);
            ctrl.tab = TrackerTab::Overview;
        }
        ctrl.recompute();
    }
    if let Some((ws, wid)) = select_task_scope {
        ctrl.scope = TrackerScope::Task {
            workspace: ws,
            work_id: wid,
        };
        ctrl.tab = TrackerTab::Overview;
        ctrl.recompute();
    }
}
