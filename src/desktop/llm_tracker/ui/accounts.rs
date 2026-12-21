//! Tab 2: Accounts & Purposes Ledger.

use super::{
    breakdown::hover_row,
    fmt::{
        badge, billing_color, clip_str, colab_cu_balance_tone, fmt_cache_pct,
        fmt_market_equiv_usd, fmt_raw_bytes_summary, fmt_row_billed, fmt_tokens_with_unknown,
        format_call_subcounts, is_colab_disconnect_call, mini_metric_bar,
        normalize_colab_hw_label, plural, section_card,
    },
    fmt_int, fmt_usd_short,
};
use super::super::{
    pricing::{now_unix, BillingMode},
    store::{fmt_relative_age, fmt_span, fmt_utc_datetime, TrackerRollup, TrackerScope},
    TrackerController, TrackerTab,
};
use crate::desktop::{design, theme};
use eframe::egui::{self, Align, Layout, RichText, Stroke, Ui};
use std::path::PathBuf;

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

    if r.accounts.is_empty() {
        design::state_card(
            ui,
            design::StateKind::Empty,
            "No accounts observed",
            "No API keys, OAuth accounts, or local endpoints have logged invocations in this scope and time window.",
            |_| {},
        );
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

                let has_meta_pills = acct.verified_plan_label.is_some()
                    || acct.verified_remaining_cu.is_some()
                    || !acct.colab_accelerators.is_empty()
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
