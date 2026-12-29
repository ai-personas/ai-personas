//! Tab 4: Economics & Hosting (Actual Spend, Cloud Credits & Deployments, Local Rig, Live Vitals, Market Rates).

use super::{
    charts::{paint_sparkline, SparklineSpec},
    compact_tokens,
    fmt::{
        badge, billing_color, colab_cu_balance_tone, colab_live_status_badge,
        colab_unprobed_status_badge, fmt_billed_usd, fmt_market_equiv_usd, fmt_raw_bytes_summary,
        fmt_row_billed, fmt_tok_s, fmt_tokens_with_unknown, fmt_usd_compact_delta,
        format_colab_accelerator_headline, format_colab_memory_spec, frameless_link, legend_dot,
        normalize_colab_hw_label, plural, responsive_grid_4, responsive_two_col,
        responsive_two_col_mut, show_instrument_card, show_section_card,
    },
    fmt_duration_ms, fmt_int, fmt_usd, fmt_usd_rate, fmt_usd_short,
};
use super::super::{
    hardware::{remote_hardware_tier_badge, LocalHardwareProfile, RemoteAcceleratorKind},
    pricing::{
        now_unix, BillingMode, CloudCreditSource, CloudDeployedInstance, CreditBurnAllocation,
        CreditKind, DeployedInstanceUsage, RateCard, BENCHMARK_RATE_PRESETS,
        CLOUD_CREDIT_TEMPLATES, CLOUD_GPU_PRESETS, COLAB_ACCELERATOR_PRESETS,
    },
    store::{fmt_span, fmt_utc_datetime, ModelRow, TrackerRollup, TrackerScope},
    EconomicsSubTab, TrackerController,
};
use crate::desktop::{design, theme};
use eframe::egui::{
    self, pos2, vec2, Align, Color32, CornerRadius, Layout, Rect, RichText, Sense, Stroke, Ui,
};
use std::{
    collections::{BTreeSet, HashMap},
    time::Duration,
};

pub(super) fn begin_edit_model_rate(ctrl: &mut TrackerController, m: &ModelRow) {
    ctrl.editing_model = Some(m.model.clone());
    ctrl.edit_in_str = format!("{:.3}", m.rate.input_per_m);
    ctrl.edit_cached_str = format!("{:.3}", m.rate.cached_read_per_m);
    ctrl.edit_write_str = format!("{:.3}", m.rate.cache_write_per_m);
    ctrl.edit_write_1h = m.rate.cache_write_1h_per_m;
    ctrl.edit_out_str = format!("{:.3}", m.rate.output_per_m);
}

pub(super) fn show_economics_tab(
    ui: &mut Ui,
    ctrl: &mut TrackerController,
    r: &TrackerRollup,
    p: theme::Palette,
) {
    let mut changed = false;

    if let Some(msg) = ctrl.status_notice.clone() {
        ui.horizontal(|ui| {
            badge(ui, &msg, p.green, p);
            if ui.small_button("Dismiss").clicked() {
                ctrl.status_notice = None;
            }
        });
        ui.add_space(6.0);
    }

    // Always-visible top summary ribbon — strictly ACTUAL usage & real credit accounts!
    show_economics_verdict_ribbon(ui, ctrl, r, p);
    ui.add_space(10.0);

    let credit_n = ctrl
        .config
        .cloud_hosting
        .credit_sources
        .iter()
        .filter(|s| s.enabled)
        .count();
    let inst_n = ctrl
        .config
        .cloud_hosting
        .deployed_instances
        .iter()
        .filter(|i| i.enabled)
        .count();
    let colab_rt_n = r.colab_summary.runtimes.len();
    let cloud_badge = (inst_n + colab_rt_n > 0)
        .then_some(inst_n + colab_rt_n)
        .or_else(|| (credit_n > 0).then_some(credit_n));
    let local_badge = (r.local_summary.calls > 0).then_some(r.local_summary.calls as usize);
    let rates_badge = (!r.models.is_empty()).then_some(r.models.len());

    let econ_tabs = [
        (EconomicsSubTab::Overview, "Overview", None),
        (EconomicsSubTab::CloudCredits, "Cloud & Credits", cloud_badge),
        (EconomicsSubTab::LocalRig, "Local Rig", local_badge),
        (EconomicsSubTab::MarketRates, "Market Rates", rates_badge),
    ];
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
        if design::segmented_tabs(
            ui,
            "llm-tracker-econ-subtabs",
            &mut ctrl.econ_tab,
            &econ_tabs,
            Some(p.accent),
        ) {
            ui.ctx().request_repaint();
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let cat_count = ctrl.catalog.models.len();
            let cat_text = if cat_count > 0 {
                format!(
                    "{cat_count} {}",
                    plural(cat_count as u64, "live rate", "live rates")
                )
            } else {
                "Built-in rates".to_owned()
            };
            let tone = if cat_count > 0 { p.teal } else { p.muted };
            let fill = p
                .panel
                .lerp_to_gamma(tone, if p.dark { 0.17 } else { 0.11 });
            let ink = p.ink_on(tone, fill);
            if ui
                .add(
                    egui::Button::new(design::mono_bold(&cat_text, 11.0_f32).color(ink))
                        .fill(fill)
                        .stroke(Stroke::new(0.8_f32, tone.gamma_multiply(0.45)))
                        .corner_radius(CornerRadius::same(8)),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(
                    "Live commercial API pricing catalogue used for market-equivalent value. Click to open Market Rates.",
                )
                .clicked()
            {
                ctrl.econ_tab = EconomicsSubTab::MarketRates;
                ui.ctx().request_repaint();
            }
        });
    });
    ui.add_space(10.0);

    egui::ScrollArea::vertical()
        .id_salt(("llm-tracker-econ-body", ctrl.econ_tab as u8))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            match ctrl.econ_tab {
                EconomicsSubTab::Overview => {
                    show_econ_overview_pillar(ui, ctrl, r, p);
                }
                EconomicsSubTab::CloudCredits => {
                    if show_econ_cloud_pillar(ui, ctrl, r, p) {
                        changed = true;
                    }
                }
                EconomicsSubTab::LocalRig => {
                    if show_econ_local_pillar(ui, ctrl, r, p) {
                        changed = true;
                    }
                }
                EconomicsSubTab::MarketRates => {
                    if show_econ_rates_pillar(ui, ctrl, r, p) {
                        changed = true;
                    }
                }
            }
            ui.add_space(16.0);
        });

    if changed {
        ctrl.save_config();
        ctrl.recompute();
    }
}

fn mono_label(ui: &mut Ui, text: impl Into<String>, color: Color32) {
    ui.label(RichText::new(text.into()).monospace().size(11.0).color(color));
}

/// Returns `true` only when a `DragValue` edit is committed (on drag release, focus loss,
/// or instant non-drag change), avoiding redundant disk writes and full rollup recomputes
/// on every frame mid-drag.
fn drag_value_committed(ui: &Ui, resp: &egui::Response) -> bool {
    let dirty_id = resp.id.with("drag-dirty");
    let finished = resp.drag_stopped() || resp.lost_focus();
    if resp.changed() {
        if !finished && (resp.dragged() || resp.has_focus()) {
            ui.ctx().data_mut(|d| d.insert_temp(dirty_id, true));
            return false;
        }
        ui.ctx().data_mut(|d| d.insert_temp(dirty_id, false));
        return true;
    }
    if finished {
        let was_dirty = ui
            .ctx()
            .data(|d| d.get_temp::<bool>(dirty_id))
            .unwrap_or(false);
        if was_dirty {
            ui.ctx().data_mut(|d| d.insert_temp(dirty_id, false));
            return true;
        }
    }
    false
}

fn show_kpi_grid_4(
    ui: &mut Ui,
    tiles: &[(&str, String, String, Color32)],
    value_size: f32,
    p: theme::Palette,
) {
    responsive_grid_4(ui, tiles.len(), |col, idx| {
        let (k, ref v, ref sub, tone) = tiles[idx];
        col.vertical(|ui| {
            ui.set_width(ui.available_width());
            ui.label(design::caption(k, p.muted));
            ui.label(design::mono_bold(v, value_size).color(p.ink_on(tone, p.panel)));
            ui.add(egui::Label::new(RichText::new(sub).size(11.0).color(p.muted)).wrap());
        });
    });
}

fn show_plinth_callout(
    ui: &mut Ui,
    title: &str,
    bold_title: bool,
    title_size: f32,
    body: &str,
    p: theme::Palette,
) {
    egui::Frame::new()
        .fill(p.plinth)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(7))
        .inner_margin(egui::Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if bold_title {
                ui.label(design::semibold(title, title_size).color(p.text));
            } else {
                ui.label(RichText::new(title).size(title_size).color(p.text));
            }
            ui.label(RichText::new(body).size(11.0).color(p.muted));
        });
}

fn remove_x_btn(ui: &mut Ui, hover_text: &str, p: theme::Palette) -> bool {
    ui.add(
        egui::Button::new(
            RichText::new("×")
                .size(12.0)
                .color(p.ink_on(p.coral, p.panel)),
        )
        .frame(false),
    )
    .on_hover_text(hover_text)
    .clicked()
}

fn labeled_text_input(
    ui: &mut Ui,
    label_w: f32,
    label: &str,
    buf: &mut String,
    hint: Option<&str>,
    p: theme::Palette,
) {
    ui.horizontal(|ui| {
        ui.add_sized(
            vec2(label_w, 20.0),
            egui::Label::new(RichText::new(label).size(12.0).color(p.muted)),
        );
        let w = (ui.available_width() - 6.0).max(140.0);
        let mut edit = egui::TextEdit::singleline(buf);
        if let Some(h) = hint {
            edit = edit.hint_text(h);
        }
        ui.add_sized(vec2(w, 22.0), edit);
    });
}

fn show_economics_verdict_ribbon(
    ui: &mut Ui,
    ctrl: &TrackerController,
    r: &TrackerRollup,
    p: theme::Palette,
) {
    let sub_monthly_total: f64 = r.subscription_roi.iter().map(|s| s.monthly_usd).sum();
    let cs = &r.cloud_summary;
    let colab = &r.colab_summary;
    let ls = &r.local_summary;

    let mut spend_parts = Vec::new();
    let mut unconfigured_spend_notes: Vec<String> = Vec::new();
    let mut has_unverified_subscription = false;
    for acct in &r.accounts {
        if acct.billing_mode == BillingMode::ColabCompute {
            continue;
        }
        if acct.billing_mode == BillingMode::SubscriptionOAuth
            && (acct.verified_monthly_usd.is_none()
                || (acct.verified_monthly_usd.is_some_and(|m| m > 0.0)
                    && !acct.verified_month_matches_usage))
        {
            has_unverified_subscription = true;
        }
        if let Some(lbl) = &acct.verified_plan_label {
            match acct.verified_monthly_usd {
                Some(m) if m > 0.0 && acct.verified_month_matches_usage => {
                    spend_parts.push(format!("{lbl} ({}/mo)", fmt_usd_short(m)));
                }
                Some(m) if m <= 0.0 => {
                    spend_parts.push(format!("{lbl} ($0)"));
                }
                _ => {}
            }
        }
    }
    if has_unverified_subscription {
        unconfigured_spend_notes.push("OAuth subscription price unverified".to_owned());
    }
    let colab_active = colab.calls > 0 || colab.estimated_cu_burned > 0.005;
    if r.total.actual_billed_usd > 0.0001 || r.total.has_unknown_cost() {
        spend_parts.push(format!(
            "{} API",
            fmt_billed_usd(r.total.actual_billed_usd, r.total.unreported_cost_calls)
        ));
    } else if colab_active {
        spend_parts.push("No direct USD".to_owned());
    }
    if cs.total_net_cash_usd > 0.0001 {
        spend_parts.push(format!("{} cloud cash", fmt_usd(cs.total_net_cash_usd)));
    }
    let colab_spend_usd = if colab_active {
        let plan_lbl = colab
            .plan_label
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("Google Colab");
        match colab.plan_monthly_usd {
            Some(m) if m > 0.0 => {
                let overage_cu = colab
                    .included_monthly_cu
                    .map_or(0.0, |inc| (colab.estimated_cu_burned - inc).max(0.0));
                let overage_usd = overage_cu * ctrl.config.colab_hosting.effective_usd_per_cu();
                if overage_usd > 0.0001 {
                    spend_parts.push(format!(
                        "{plan_lbl} ({}/mo + {} overage · ~{:.2} CU)",
                        fmt_usd_short(m),
                        fmt_usd(overage_usd),
                        colab.estimated_cu_burned,
                    ));
                } else {
                    spend_parts.push(format!(
                        "{plan_lbl} ({}/mo · ~{:.2} CU)",
                        fmt_usd_short(m),
                        colab.estimated_cu_burned,
                    ));
                }
                m + overage_usd
            }
            Some(_) => {
                if colab.estimated_cu_burned > 0.005 {
                    spend_parts.push(format!(
                        "{plan_lbl} ($0 · ~{:.2} CU)",
                        colab.estimated_cu_burned,
                    ));
                } else {
                    spend_parts.push(format!("{plan_lbl} ($0)"));
                }
                0.0
            }
            None => {
                let slug = ctrl
                    .config
                    .colab_hosting
                    .plan_slug
                    .trim()
                    .to_ascii_lowercase();
                let is_explicit_payg =
                    matches!(slug.as_str(), "payg" | "pay_as_you_go" | "colab_payg");
                if is_explicit_payg && ctrl.config.colab_hosting.effective_usd_per_cu() > 0.0 {
                    if colab.estimated_cu_burned > 0.005 || colab.estimated_cu_cost_usd > 0.0001 {
                        spend_parts.push(format!(
                            "{plan_lbl} (~{:.2} CU · ~{})",
                            colab.estimated_cu_burned,
                            fmt_usd(colab.estimated_cu_cost_usd),
                        ));
                    }
                    colab.estimated_cu_cost_usd
                } else {
                    unconfigured_spend_notes
                        .push("Colab plan unconfigured (CU spend unknown)".to_owned());
                    if colab.estimated_cu_burned > 0.005 {
                        let est_note = if colab.estimated_cu_cost_usd > 0.0001 {
                            format!(" (~{} est.)", fmt_usd_short(colab.estimated_cu_cost_usd))
                        } else {
                            String::new()
                        };
                        if ctrl.config.colab_hosting.has_explicit_plan() {
                            spend_parts.push(format!(
                                "{plan_lbl} (~{:.2} CU{est_note})",
                                colab.estimated_cu_burned,
                            ));
                        } else {
                            spend_parts.push(format!(
                                "~{:.2} CU Colab{est_note}",
                                colab.estimated_cu_burned,
                            ));
                        }
                    }
                    0.0
                }
            }
        }
    } else {
        0.0
    };
    let has_unconfigured_cloud =
        r.by_billing.contains_key(&BillingMode::CloudSelfHosted) && cs.instances.is_empty();
    if has_unconfigured_cloud {
        unconfigured_spend_notes.push("Cloud instance hourly rate unconfigured".to_owned());
    }
    let local_active = ls.calls > 0 || r.by_billing.contains_key(&BillingMode::LocalSelfHosted);
    let local_rate_configured = ctrl.config.local_hosting.hourly_power_usd() > 1e-9;
    if local_active {
        if !local_rate_configured {
            unconfigured_spend_notes.push("Local electricity rate unconfigured".to_owned());
        } else if ls.actual_power_usd <= 1e-9 {
            unconfigured_spend_notes.push("Local inference power unmeasured".to_owned());
        }
    }
    if ls.actual_power_usd > 0.0001 {
        spend_parts.push(format!("{} local power", fmt_usd(ls.actual_power_usd)));
    }
    let has_unconfigured_spend = !unconfigured_spend_notes.is_empty();
    let real_out_of_pocket = r.total.actual_billed_usd
        + sub_monthly_total
        + cs.total_net_cash_usd
        + colab_spend_usd
        + ls.actual_power_usd;
    let real_sub = if !spend_parts.is_empty() {
        spend_parts.join(" · ")
    } else if has_unconfigured_spend {
        unconfigured_spend_notes.join(" · ")
    } else {
        format!(
            "Across {} observed {}",
            r.accounts.len(),
            plural(r.accounts.len() as u64, "account", "accounts"),
        )
    };
    let direct_api_line = if r.total.measured_cost_calls > 0
        || r.total.estimated_billed_usd > 1e-9
        || r.total.has_unknown_cost()
    {
        format!(
            "Direct API billed: {} (measured {} across {} {}, est. {})",
            fmt_billed_usd(r.total.actual_billed_usd, r.total.unreported_cost_calls),
            fmt_usd(r.total.measured_billed_usd),
            r.total.measured_cost_calls,
            plural(r.total.measured_cost_calls, "call", "calls"),
            fmt_usd(r.total.estimated_billed_usd),
        )
    } else if r.total.calls == 0 {
        "Direct API billed: — (no calls in scope)".to_owned()
    } else {
        "Direct API billed: none (no direct USD API charges in scope)".to_owned()
    };
    let mut spend_hover_lines = vec![direct_api_line];
    if r.total.unreported_cost_calls > 0 {
        spend_hover_lines.push(format!(
            "Unknown/unreported API cost: {} {}",
            r.total.unreported_cost_calls,
            plural(r.total.unreported_cost_calls, "call", "calls"),
        ));
    }
    if r.total.uncertain_calls > 0 {
        spend_hover_lines.push(format!(
            "Uncertain (Lane C): {} {} dispatched before crash — remote provider tokens & cost unknown",
            r.total.uncertain_calls,
            plural(r.total.uncertain_calls, "call", "calls"),
        ));
    }
    if let Some(raw_bytes) = fmt_raw_bytes_summary(&r.total) {
        spend_hover_lines.push(format!("Raw bytes observed: {raw_bytes}"));
    }
    if sub_monthly_total > 0.0001 {
        spend_hover_lines.push(format!(
            "Verified OAuth subscriptions: {}/mo",
            fmt_usd(sub_monthly_total)
        ));
    }
    if cs.total_net_cash_usd > 0.0001 {
        spend_hover_lines.push(format!(
            "Cloud deployments net cash: {}",
            fmt_usd(cs.total_net_cash_usd)
        ));
    }
    if colab_active {
        let cu_desc = match colab.plan_monthly_usd {
            Some(m) if m > 0.0 => format!(
                "{}/mo plan (~{} ref CU value)",
                fmt_usd_short(m),
                fmt_usd(colab.estimated_cu_cost_usd),
            ),
            Some(_) => "$0.00 on Colab Free".to_owned(),
            None if colab_spend_usd > 0.0001 => {
                format!("~{} pay-as-you-go CU", fmt_usd(colab_spend_usd))
            }
            None => format!(
                "~{} est. CU ref (actual Colab plan spend unknown until plan is configured)",
                fmt_usd(colab.estimated_cu_cost_usd),
            ),
        };
        spend_hover_lines.push(format!(
            "Google Colab Compute Units: ~{:.2} CU · {cu_desc}",
            colab.estimated_cu_burned,
        ));
    }
    if ls.actual_power_usd > 0.0001 {
        spend_hover_lines.push(format!(
            "Local electricity estimate: {}",
            fmt_usd(ls.actual_power_usd)
        ));
    }
    for note in &unconfigured_spend_notes {
        spend_hover_lines.push(format!("Unconfigured / unknown: {note}"));
    }
    let spend_hover = spend_hover_lines.join("\n");

    let active_credit_accts = ctrl
        .config
        .cloud_hosting
        .credit_sources
        .iter()
        .filter(|s| s.enabled && s.amount_usd > 0.0)
        .count();
    let show_openrouter_credits = matches!(r.scope, TrackerScope::Global)
        || r.accounts
            .iter()
            .any(|a| a.provider_label.to_ascii_lowercase().contains("openrouter"));
    let cloud_credit_card = if active_credit_accts > 0 {
        Some((
            "CLOUD CREDITS LEFT",
            fmt_usd(cs.total_credits_remaining_usd),
            format!(
                "{} used of {} across {} cloud {}",
                fmt_usd(cs.total_credits_used_usd),
                fmt_usd(cs.total_credit_pool_usd),
                active_credit_accts,
                if active_credit_accts == 1 {
                    "account"
                } else {
                    "accounts"
                }
            ),
            if cs.total_credits_remaining_usd > 0.0 {
                p.green
            } else {
                p.coral
            },
        ))
    } else if let Some(bal_cu) = colab.live_balance_cu {
        let rate_note = colab
            .live_consumption_rate_hourly
            .filter(|&v| v > 0.0)
            .map(|rate| format!(" · {rate:.2} CU/hr"))
            .unwrap_or_default();
        let is_free_plan = colab.plan_monthly_usd.is_some_and(|m| m <= 0.0);
        Some((
            "COLAB COMPUTE UNITS",
            format!("{bal_cu:.1} CU"),
            format!("Google Colab live balance{rate_note}"),
            colab_cu_balance_tone(bal_cu, is_free_plan, p),
        ))
    } else {
        show_openrouter_credits
            .then_some(r.openrouter_free.as_ref())
            .flatten()
            .and_then(|or| or.key_quota.as_ref())
            .filter(|kq| !kq.is_free_tier)
            .and_then(|kq| kq.limit_remaining_usd)
            .map(|rem| {
                (
                    "API KEY CREDITS LEFT",
                    fmt_usd(rem),
                    "OpenRouter prepaid key balance".to_owned(),
                    p.teal,
                )
            })
    };

    let self_hosted_tokens = cs
        .total_deployed_tokens
        .saturating_add(colab.total_tokens)
        .saturating_add(ls.total_tokens);
    let self_hosted_api =
        cs.total_deployed_api_equiv_usd + colab.hypothetical_api_usd + ls.hypothetical_api_usd;
    let self_hosted_unreported_tok: u64 = [
        BillingMode::CloudSelfHosted,
        BillingMode::ColabCompute,
        BillingMode::LocalSelfHosted,
    ]
    .iter()
    .filter_map(|m| r.by_billing.get(m))
    .map(|b| b.unreported_token_calls)
    .sum();
    let self_hosted_card = if self_hosted_tokens > 0 {
        let mut parts = Vec::new();
        if cs.total_deployed_tokens > 0 {
            parts.push(format!("Cloud {}", compact_tokens(cs.total_deployed_tokens)));
        }
        if colab.total_tokens > 0 {
            parts.push(format!("Colab {}", compact_tokens(colab.total_tokens)));
        }
        if ls.total_tokens > 0 {
            parts.push(format!("Local {}", compact_tokens(ls.total_tokens)));
        }
        Some((
            "SELF-HOSTED USAGE",
            format!("{} tok", compact_tokens(self_hosted_tokens)),
            format!(
                "{} · {} API eq",
                parts.join(" + "),
                fmt_market_equiv_usd(
                    self_hosted_api,
                    self_hosted_tokens,
                    self_hosted_unreported_tok,
                ),
            ),
            if colab.total_tokens > 0 && cs.total_deployed_tokens == 0 && ls.total_tokens == 0 {
                p.blue
            } else {
                p.teal
            },
        ))
    } else if !cs.instances.is_empty() {
        Some((
            "SELF-HOSTED USAGE",
            format!("{} deployed", cs.instances.len()),
            format!(
                "0 matched tok yet · {} cloud billed",
                fmt_usd(cs.total_instance_cost_usd)
            ),
            p.blue,
        ))
    } else {
        None
    };

    let has_verified_zero_spend = r.total.measured_cost_calls > 0
        || (!cs.instances.is_empty() && cs.total_net_cash_usd <= 1e-9)
        || (colab_active && colab.plan_monthly_usd.is_some_and(|m| m <= 0.0))
        || r.accounts.iter().any(|a| {
            a.billing_mode == BillingMode::FreeApi
                || (a.billing_mode == BillingMode::SubscriptionOAuth
                    && a.verified_monthly_usd.is_some_and(|m| m <= 0.0))
        });
    let (actual_spend_headline, actual_spend_tone) = if r.total.has_unknown_cost() {
        (
            fmt_billed_usd(real_out_of_pocket, r.total.unreported_cost_calls),
            p.amber,
        )
    } else if has_unconfigured_spend {
        if real_out_of_pocket > 0.0001 {
            (format!("{} + unknown", fmt_usd(real_out_of_pocket)), p.amber)
        } else {
            ("unknown".to_owned(), p.amber)
        }
    } else if real_out_of_pocket > 0.001 {
        (fmt_usd(real_out_of_pocket), p.purple)
    } else if real_out_of_pocket > 1e-9 {
        let lbl = if real_out_of_pocket >= 0.0001 {
            fmt_usd(real_out_of_pocket)
        } else {
            "<$0.0001".to_owned()
        };
        (lbl, p.teal)
    } else if r.total.calls > 0 && has_verified_zero_spend {
        ("$0.00".to_owned(), p.green)
    } else if r.total.calls == 0 {
        ("—".to_owned(), p.muted)
    } else {
        ("unknown".to_owned(), p.amber)
    };
    let mut cards: Vec<(&str, String, String, Color32, Option<String>)> = Vec::with_capacity(4);
    cards.push((
        "ACTUAL SPEND",
        actual_spend_headline,
        real_sub,
        actual_spend_tone,
        Some(spend_hover),
    ));
    let mut total_notes = Vec::new();
    if r.total.uncertain_calls > 0 {
        total_notes.push(format!("{} uncertain (Lane C)", r.total.uncertain_calls));
    }
    if r.total.abandoned > 0 {
        total_notes.push(format!("{} abandoned", r.total.abandoned));
    }
    let total_ab_note = if total_notes.is_empty() {
        String::new()
    } else {
        format!(" · {}", total_notes.join(" · "))
    };
    cards.push((
        "HYPOTHETICAL API VALUE",
        fmt_market_equiv_usd(
            r.total.market_equiv_usd,
            r.total.total_tokens,
            r.total.unreported_token_calls,
        ),
        format!(
            "Est. market rate for {} tok ({} {}{total_ab_note})",
            fmt_tokens_with_unknown(r.total.total_tokens, r.total.unreported_token_calls),
            fmt_int(r.total.calls),
            plural(r.total.calls, "call", "calls"),
        ),
        if r.total.has_unknown_tokens() && r.total.total_tokens == 0 {
            p.amber
        } else {
            p.accent
        },
        None,
    ));
    if let Some((k, v, sub, tone)) = cloud_credit_card {
        cards.push((k, v, sub, tone, None));
    }
    if let Some((k, v, sub, tone)) = self_hosted_card {
        cards.push((k, v, sub, tone, None));
    }

    let render_card = |col: &mut Ui, idx: usize| {
        let (k, ref v, ref sub, tone, ref hover) = cards[idx];
        let inner = egui::Frame::new()
            .fill(p.panel)
            .stroke(Stroke::new(0.9_f32, p.border))
            .corner_radius(CornerRadius::same(9))
            .inner_margin(egui::Margin::symmetric(11, 8))
            .shadow(p.shadow())
            .show(col, |ui| {
                ui.set_width(ui.available_width());
                ui.label(design::caption(k, p.muted));
                let val_resp =
                    ui.label(design::semibold(v, 20.0_f32).color(p.ink_on(tone, p.panel)));
                if let Some(tip) = hover {
                    val_resp.on_hover_text(tip);
                }
                let sub_resp = ui.add(
                    egui::Label::new(RichText::new(sub).size(11.0).color(p.muted)).truncate(),
                );
                if let Some(tip) = hover {
                    sub_resp.on_hover_text(tip);
                } else {
                    sub_resp.on_hover_text(sub);
                }
            });
        design::specimen_card_chrome(
            col.painter(),
            inner.response.rect,
            9.0,
            Some(tone),
            p,
            p.dark,
        );
    };
    let avail = ui.available_width();
    let max_cols = if avail >= 860.0 {
        4
    } else if avail >= 480.0 {
        2
    } else {
        1
    };
    let cols = cards.len().clamp(1, max_cols);
    if cols == 1 {
        for idx in 0..cards.len() {
            if idx > 0 {
                ui.add_space(6.0);
            }
            render_card(ui, idx);
        }
    } else if cards.len() <= cols {
        ui.columns(cards.len(), |columns| {
            for (c, col) in columns.iter_mut().enumerate() {
                render_card(col, c);
            }
        });
    } else {
        responsive_grid_4(ui, cards.len(), render_card);
    }
}

// ── Pillar 1: Active Accounts & Actual Hosting Usage Rollup (ZERO What-If Charts!) ──

fn show_econ_overview_pillar(
    ui: &mut Ui,
    ctrl: &mut TrackerController,
    r: &TrackerRollup,
    p: theme::Palette,
) {
    // Section A: Real Observed Provider Accounts & Live-Retrieved Funding Provenance (READ-ONLY — NEVER FAKE!)
    show_section_card(ui, p, Some(p.teal), |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                design::semibold("Observed Provider Accounts", theme::SUBHEADING_TEXT)
                    .color(p.text),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if theme::tinted_btn(ui, "Refresh live plans", p.accent)
                    .on_hover_text(
                        "Re-query actual live subscription tier, key quota & Colab Compute Units from Codex, OpenRouter, and Google Colab CLI (stored per billing month)",
                    )
                    .clicked()
                {
                    ctrl.refresh_live_plans();
                }
                badge(
                    ui,
                    &format!(
                        "{} observed {}",
                        r.accounts.len(),
                        if r.accounts.len() == 1 {
                            "account"
                        } else {
                            "accounts"
                        }
                    ),
                    p.teal,
                    p,
                );
            });
        });
        ui.label(
            RichText::new(
                "Live-verified plans, quotas, actual spend, and hypothetical API value retrieved from each provider (Codex account/read, OpenRouter /api/v1/key & Google Colab CLI) and cached per billing month.",
            )
            .size(11.0)
            .color(p.muted),
        );
        ui.add_space(8.0);

        if r.accounts.is_empty() {
            ui.label(
                RichText::new("No accounts observed in this scope and time window yet.")
                    .size(11.5)
                    .color(p.muted),
            );
        }

        for (a_idx, acct) in r.accounts.iter().enumerate() {
            if a_idx > 0 {
                design::divider_h(ui);
            }
            let tone = billing_color(acct.billing_mode, p);
            egui::Frame::new()
                .fill(Color32::TRANSPARENT)
                .stroke(Stroke::NONE)
                .inner_margin(egui::Margin::symmetric(4, 9))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 7.0;
                        badge(ui, acct.billing_mode.short_badge(), tone, p);
                        ui.label(design::semibold(&acct.display_name, 13.0_f32).color(p.text));
                        badge(ui, &format!("acct:{}", acct.short_hash), p.muted, p);
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            let mut parts = Vec::new();
                            if acct.metrics.uncertain_calls > 0 {
                                parts.push(format!("{} uncertain", acct.metrics.uncertain_calls));
                            }
                            if acct.metrics.abandoned > 0 {
                                parts.push(format!("{} abandoned", acct.metrics.abandoned));
                            }
                            let ab_part = if parts.is_empty() {
                                String::new()
                            } else {
                                format!(" ({})", parts.join(", "))
                            };
                            mono_label(
                                ui,
                                format!(
                                    "{} · {} tok · {} {}{ab_part}",
                                    fmt_span(acct.first_used_unix, acct.last_used_unix),
                                    fmt_tokens_with_unknown(
                                        acct.metrics.total_tokens,
                                        acct.metrics.unreported_token_calls,
                                    ),
                                    fmt_int(acct.metrics.calls),
                                    plural(acct.metrics.calls, "call", "calls"),
                                ),
                                p.muted,
                            );
                        });
                    });
                    ui.add_space(6.0);

                    match acct.billing_mode {
                        BillingMode::SubscriptionOAuth => {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                if let Some(plan_lbl) = &acct.verified_plan_label {
                                    let (plan_text, plan_tone) = match acct.verified_monthly_usd {
                                        Some(m) if m > 0.0 => (
                                            format!(
                                                "Actual plan: {plan_lbl} ({}/mo list)",
                                                fmt_usd_short(m)
                                            ),
                                            p.purple,
                                        ),
                                        Some(_) => {
                                            (format!("Actual plan: {plan_lbl} ($0/mo)"), p.green)
                                        }
                                        None => (format!("Actual plan: {plan_lbl}"), p.teal),
                                    };
                                    badge(ui, &plan_text, plan_tone, p);
                                    if let (Some(src), Some(ts)) =
                                        (&acct.verified_source, acct.verified_at_unix)
                                    {
                                        let month_note = if acct.verified_month_matches_usage {
                                            format!("Verified via {src} · {}", fmt_utc_datetime(ts))
                                        } else {
                                            format!(
                                                "Current plan via {src} ({}) · prior month unrecorded",
                                                fmt_utc_datetime(ts)
                                            )
                                        };
                                        ui.label(
                                            RichText::new(month_note).size(11.0).color(p.muted),
                                        );
                                    }
                                } else {
                                    let lower_prov = acct.provider_label.to_ascii_lowercase();
                                    if lower_prov.contains("colab") {
                                        let (lbl, tone, tip) = colab_unprobed_status_badge(ctrl, p);
                                        badge(ui, lbl, tone, p).on_hover_text(tip);
                                    } else {
                                        let retrieving_copy = if lower_prov.contains("chatgpt")
                                            || lower_prov.contains("openai")
                                            || lower_prov.contains("codex")
                                        {
                                            "Plan: Retrieving live from Codex…"
                                        } else {
                                            "Plan: Retrieving live from provider…"
                                        };
                                        badge(ui, retrieving_copy, p.amber, p);
                                    }
                                }

                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let mkt_str = fmt_market_equiv_usd(
                                        acct.metrics.market_equiv_usd,
                                        acct.metrics.total_tokens,
                                        acct.metrics.unreported_token_calls,
                                    );
                                    match acct.verified_monthly_usd {
                                        Some(m) if m > 0.0 && acct.verified_month_matches_usage => {
                                            if acct.metrics.total_tokens > 0 {
                                                let mult = acct.metrics.market_equiv_usd / m;
                                                badge(
                                                    ui,
                                                    &format!("{mult:.1}× plan value"),
                                                    p.purple,
                                                    p,
                                                );
                                            }
                                            let eff_m = (acct.metrics.total_tokens > 0).then_some(
                                                m * 1_000_000.0
                                                    / acct.metrics.total_tokens as f64,
                                            );
                                            mono_label(
                                                ui,
                                                format!(
                                                    "Plan {}/mo | Est. API equiv. {mkt_str}{}",
                                                    fmt_usd_short(m),
                                                    eff_m
                                                        .map(|e| format!(" ({}/1M)", fmt_usd(e)))
                                                        .unwrap_or_default()
                                                ),
                                                p.ink_on(p.accent, p.panel),
                                            );
                                        }
                                        Some(m) if m > 0.0 => {
                                            mono_label(
                                                ui,
                                                format!(
                                                    "Prior-month plan unrecorded ({}/mo current) | Est. API equiv. {mkt_str}",
                                                    fmt_usd_short(m),
                                                ),
                                                p.ink_on(p.amber, p.panel),
                                            );
                                        }
                                        Some(_) => {
                                            mono_label(
                                                ui,
                                                format!(
                                                    "Verified $0/mo plan | Est. API equiv. {mkt_str}",
                                                ),
                                                p.ink_on(p.green, p.panel),
                                            );
                                        }
                                        None => {
                                            mono_label(
                                                ui,
                                                format!(
                                                    "Plan spend unknown | Est. API equiv. {mkt_str}",
                                                ),
                                                p.ink_on(p.amber, p.panel),
                                            );
                                        }
                                    }
                                });
                            });
                            if acct.plan_history.len() > 1 {
                                ui.add_space(4.0);
                                let trail = acct
                                    .plan_history
                                    .iter()
                                    .map(|(mo, lbl, usd)| match usd {
                                        Some(m) if *m > 0.0 => {
                                            format!("{mo}: {lbl} ({}/mo)", fmt_usd_short(*m))
                                        }
                                        Some(_) => format!("{mo}: {lbl} ($0)"),
                                        None => format!("{mo}: {lbl}"),
                                    })
                                    .collect::<Vec<_>>()
                                    .join("  →  ");
                                mono_label(ui, format!("Recorded plan history: {trail}"), p.muted);
                            }
                        }
                        BillingMode::FreeApi => {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                let plan_lbl = acct
                                    .verified_plan_label
                                    .as_deref()
                                    .unwrap_or("Provider Free Tier");
                                badge(ui, &format!("Actual plan: {plan_lbl} ($0)"), p.green, p);
                                if acct.provider_label.to_ascii_lowercase().contains("openrouter") {
                                    if let Some(or) = &r.openrouter_free {
                                        let matched_kq = or
                                            .all_key_quotas
                                            .iter()
                                            .find(|k| {
                                                !acct.account_sha256.is_empty()
                                                    && k.matched_account_hashes
                                                        .iter()
                                                        .any(|h| h == &acct.account_sha256)
                                            })
                                            .or(or.key_quota.as_ref());
                                        if let Some(kq) = matched_kq {
                                            if kq.is_free_tier {
                                                if let Some(lim) = kq.limit_usd {
                                                    badge(
                                                        ui,
                                                        &format!(
                                                            "Key safety cap: {} (not cash)",
                                                            fmt_usd_short(lim)
                                                        ),
                                                        p.muted,
                                                        p,
                                                    );
                                                }
                                            }
                                        }
                                        if or.daily_limit_hit_today {
                                            badge(
                                                ui,
                                                &format!("{0}/{0} daily cap hit", or.daily_cap),
                                                p.coral,
                                                p,
                                            );
                                        }
                                    }
                                }
                                if let (Some(src), Some(ts)) =
                                    (&acct.verified_source, acct.verified_at_unix)
                                {
                                    ui.label(
                                        RichText::new(format!(
                                            "Verified via {src} · {}",
                                            fmt_utc_datetime(ts)
                                        ))
                                        .size(11.0)
                                        .color(p.muted),
                                    );
                                }
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let (lbl, tone) = if acct.metrics.has_unknown_cost() {
                                        (
                                            format!(
                                                "Actual {} | Est. API equiv. {}",
                                                fmt_billed_usd(
                                                    acct.metrics.actual_billed_usd,
                                                    acct.metrics.unreported_cost_calls,
                                                ),
                                                fmt_market_equiv_usd(
                                                    acct.metrics.market_equiv_usd,
                                                    acct.metrics.total_tokens,
                                                    acct.metrics.unreported_token_calls,
                                                ),
                                            ),
                                            p.amber,
                                        )
                                    } else if acct.metrics.calls == 0 {
                                        ("Idle in scope · 0 calls".to_owned(), p.muted)
                                    } else {
                                        (
                                            format!(
                                                "Free tier (no API charge) | Est. API equiv. {}",
                                                fmt_market_equiv_usd(
                                                    acct.metrics.market_equiv_usd,
                                                    acct.metrics.total_tokens,
                                                    acct.metrics.unreported_token_calls,
                                                ),
                                            ),
                                            p.green,
                                        )
                                    };
                                    mono_label(ui, lbl, p.ink_on(tone, p.panel));
                                });
                            });
                        }
                        BillingMode::PayPerToken => {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                ui.label(
                                    RichText::new("Funding: Direct Pay-Per-Token API Key")
                                        .size(11.0)
                                        .color(p.text),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    mono_label(
                                        ui,
                                        format!(
                                            "{} · Market {}",
                                            fmt_row_billed(
                                                &acct.metrics,
                                                Some(acct.billing_mode),
                                                "Est. API",
                                            ),
                                            fmt_market_equiv_usd(
                                                acct.metrics.market_equiv_usd,
                                                acct.metrics.total_tokens,
                                                acct.metrics.unreported_token_calls,
                                            ),
                                        ),
                                        p.ink_on(p.amber, p.panel),
                                    );
                                });
                            });
                        }
                        BillingMode::CloudSelfHosted => {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new("Funding: Deployed Cloud GPU Instance")
                                        .size(11.0)
                                        .color(p.text),
                                );
                                if ui.small_button("View Cloud Deployments →").clicked() {
                                    ctrl.econ_tab = EconomicsSubTab::CloudCredits;
                                }
                            });
                        }
                        BillingMode::ColabCompute => {
                            let is_free_plan =
                                acct.verified_monthly_usd.is_some_and(|m| m <= 0.0);
                            let cu_cost_tag = if is_free_plan {
                                "$0 Free".to_owned()
                            } else if acct.verified_monthly_usd.is_none()
                                && acct.colab_estimated_cu_cost_usd <= 0.0001
                            {
                                "plan unknown".to_owned()
                            } else {
                                format!(
                                    "~{} est.",
                                    fmt_usd_short(acct.colab_estimated_cu_cost_usd)
                                )
                            };
                            let summary_text = format!(
                                "No direct USD · ~{:.2} CU ({cu_cost_tag}) | Est. API equiv. {}",
                                acct.colab_estimated_cu_burned,
                                fmt_market_equiv_usd(
                                    acct.metrics.market_equiv_usd,
                                    acct.metrics.total_tokens,
                                    acct.metrics.unreported_token_calls,
                                ),
                            );
                            let summary_col = p.ink_on(p.blue, p.panel);
                            let mut summary_wrapped = false;
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = vec2(8.0, 4.0);
                                if let Some(plan_lbl) = &acct.verified_plan_label {
                                    let plan_text = match acct.verified_monthly_usd {
                                        Some(m) if m > 0.0 => {
                                            format!("Plan: {plan_lbl} ({}/mo)", fmt_usd_short(m))
                                        }
                                        Some(_) => format!("Plan: {plan_lbl} ($0/mo)"),
                                        None => format!("Plan: {plan_lbl}"),
                                    };
                                    badge(ui, &plan_text, p.blue, p);
                                } else if let Some(live) = &ctrl.colab_live {
                                    let (lbl, tone) = colab_live_status_badge(live, p);
                                    badge(ui, lbl, tone, p).on_hover_text(&live.status_summary);
                                } else {
                                    let (lbl, tone, tip) = colab_unprobed_status_badge(ctrl, p);
                                    badge(ui, lbl, tone, p).on_hover_text(tip);
                                }
                                if let Some(rem_cu) = acct.verified_remaining_cu {
                                    let cu_lbl = match acct.verified_included_cu.filter(|&v| v > 0.0)
                                    {
                                        Some(inc) => format!("{rem_cu:.1} / {inc:.0} CU left"),
                                        None => format!("{rem_cu:.1} CU left"),
                                    };
                                    badge(
                                        ui,
                                        &cu_lbl,
                                        colab_cu_balance_tone(rem_cu, is_free_plan, p),
                                        p,
                                    );
                                } else if acct.verified_plan_label.is_some() {
                                    if let Some(live) = &ctrl.colab_live {
                                        let (lbl, tone) = colab_live_status_badge(live, p);
                                        badge(ui, lbl, tone, p)
                                            .on_hover_text(&live.status_summary);
                                    }
                                }
                                for hw_lbl in &acct.colab_accelerators {
                                    let clean_hw = normalize_colab_hw_label(hw_lbl);
                                    badge(ui, &clean_hw, p.teal, p);
                                }
                                if ui.small_button("View Colab Runtimes →").clicked() {
                                    ctrl.econ_tab = EconomicsSubTab::CloudCredits;
                                }
                                let summary_w = egui::WidgetText::from(
                                    RichText::new(&summary_text).monospace().size(11.0),
                                )
                                .into_galley(
                                    ui,
                                    Some(egui::TextWrapMode::Extend),
                                    f32::INFINITY,
                                    egui::FontSelection::Default,
                                )
                                .size()
                                .x;
                                if summary_w + 8.0 <= ui.available_size_before_wrap().x {
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        mono_label(ui, summary_text.as_str(), summary_col);
                                    });
                                } else {
                                    summary_wrapped = true;
                                }
                            });
                            if summary_wrapped {
                                ui.add_space(3.0);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(summary_text)
                                            .monospace()
                                            .size(11.0)
                                            .color(summary_col),
                                    )
                                    .wrap(),
                                );
                            }
                            if let (Some(src), Some(ts)) =
                                (&acct.verified_source, acct.verified_at_unix)
                            {
                                ui.add_space(3.0);
                                ui.label(
                                    RichText::new(format!(
                                        "Verified via {src} · {}",
                                        fmt_utc_datetime(ts)
                                    ))
                                    .size(11.0)
                                    .color(p.muted),
                                );
                            }
                        }
                        BillingMode::LocalSelfHosted => {
                            let local_acct_count = r
                                .accounts
                                .iter()
                                .filter(|a| a.billing_mode == BillingMode::LocalSelfHosted)
                                .count();
                            let acct_power_usd = if local_acct_count <= 1 {
                                r.local_summary.actual_power_usd
                            } else {
                                (acct.metrics.elapsed_ms_total as f64 / 3_600_000.0)
                                    * ctrl.config.local_hosting.hourly_power_usd()
                            };
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "Funding: Local Hardware ({})",
                                        ctrl.config.local_hosting.hardware_label
                                    ))
                                    .size(11.0)
                                    .color(p.text),
                                );
                                if ui.small_button("View Local Hardware Usage →").clicked() {
                                    ctrl.econ_tab = EconomicsSubTab::LocalRig;
                                }
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    let power_rate_configured =
                                        ctrl.config.local_hosting.hourly_power_usd() > 1e-9;
                                    let mkt_str = fmt_market_equiv_usd(
                                        acct.metrics.market_equiv_usd,
                                        acct.metrics.total_tokens,
                                        acct.metrics.unreported_token_calls,
                                    );
                                    let (label_txt, tone) = if !power_rate_configured {
                                        (
                                            format!(
                                                "Power unknown (rate unconfigured) | Est. API equiv. {mkt_str}"
                                            ),
                                            p.amber,
                                        )
                                    } else if acct_power_usd >= 0.0001 {
                                        (
                                            format!(
                                                "Est. power {} (no API charge) | Est. API equiv. {mkt_str}",
                                                fmt_usd(acct_power_usd),
                                            ),
                                            p.teal,
                                        )
                                    } else if acct.metrics.elapsed_ms_total > 0 {
                                        (
                                            format!(
                                                "Est. power <$0.0001 (no API charge) | Est. API equiv. {mkt_str}"
                                            ),
                                            p.teal,
                                        )
                                    } else {
                                        (
                                            format!(
                                                "Power unmeasured | Est. API equiv. {mkt_str}"
                                            ),
                                            p.amber,
                                        )
                                    };
                                    mono_label(ui, label_txt, p.ink_on(tone, p.panel));
                                });
                            });
                        }
                    }
                });
        }
    });

    ui.add_space(10.0);

    // Section B: Actual Self-Hosted Infrastructure Summary (Cloud Deployments + Local Hardware)
    let cs = &r.cloud_summary;
    let ls = &r.local_summary;
    let avail = ui.available_width();
    let two_col = avail >= 720.0;
    let avail_bucket = (avail / 16.0).round() as i32;
    let infra_row_h_id = egui::Id::new(("econ-overview-infra-row-h", avail_bucket));
    let stored_infra_h = if two_col {
        ui.ctx()
            .data(|d| d.get_temp::<f32>(infra_row_h_id))
            .unwrap_or(0.0)
    } else {
        0.0
    };
    let infra_min_h = if two_col { stored_infra_h } else { 0.0 };

    let (left_h, right_h) = responsive_two_col_mut(
        ui,
        ctrl,
        720.0,
        |ui, ctrl| {
            // Left card: Cloud Credits & Deployed LLM Instances (ACTUAL ONLY)
            show_section_card(ui, p, Some(p.blue), |ui| {
                if infra_min_h > 0.0 {
                    ui.set_min_height(infra_min_h);
                }
                ui.vertical(|ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            design::semibold(
                                "Cloud Credits & Deployed LLMs",
                                theme::SUBHEADING_TEXT,
                            )
                            .color(p.text),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if frameless_link(ui, "Manage Cloud & Credits →", p.blue, p) {
                                ctrl.econ_tab = EconomicsSubTab::CloudCredits;
                            }
                        });
                    });
                    ui.add_space(6.0);
                    if cs.allocations.is_empty()
                        && cs.instances.is_empty()
                        && r.colab_summary.calls == 0
                        && r.colab_summary.live_balance_cu.is_none()
                    {
                        ui.label(
                            RichText::new(
                                "No cloud credit accounts, Colab runtimes, or deployed LLM instances registered yet.",
                            )
                            .size(11.0)
                            .color(p.muted),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(
                                "Connect Google Colab CLI (GPU/TPU) or register GCP / AWS / RunPod / Lambda credits and deployed GPU instances to track exact CU/credit burn, token volume, and hypothetical API value.",
                            )
                            .size(11.0)
                            .color(p.muted),
                        );
                    } else {
                        if r.colab_summary.calls > 0 || r.colab_summary.live_balance_cu.is_some() {
                            let colab = &r.colab_summary;
                            let bal_str = colab
                                .live_balance_cu
                                .map(|b| format!("{b:.1} CU left"))
                                .unwrap_or_else(|| "balance —".to_owned());
                            mono_label(
                                ui,
                                format!(
                                    "Google Colab CLI: {} {} · {} tok ({} {}) · ~{:.2} CU · {bal_str}",
                                    colab.runtimes.len(),
                                    plural(colab.runtimes.len() as u64, "runtime", "runtimes"),
                                    compact_tokens(colab.total_tokens),
                                    fmt_int(colab.calls),
                                    plural(colab.calls, "call", "calls"),
                                    colab.estimated_cu_burned,
                                ),
                                p.ink_on(p.blue, p.panel),
                            );
                        }
                        if !cs.allocations.is_empty() || !cs.instances.is_empty() {
                            mono_label(
                                ui,
                                format!(
                                    "Credits: {} used · {} left (pool {})",
                                    fmt_usd(cs.total_credits_used_usd),
                                    fmt_usd(cs.total_credits_remaining_usd),
                                    fmt_usd(cs.total_credit_pool_usd)
                                ),
                                p.ink_on(p.green, p.panel),
                            );
                            mono_label(
                                ui,
                                format!(
                                    "Deployed instances: {} · Actual traffic: {} tok ({} {})",
                                    cs.instances.len(),
                                    compact_tokens(cs.total_deployed_tokens),
                                    fmt_int(cs.total_deployed_calls),
                                    plural(cs.total_deployed_calls, "call", "calls"),
                                ),
                                p.text,
                            );
                            mono_label(
                                ui,
                                format!(
                                    "Instance cost: {} (net cash {}) · Hypothetical API: ~{}",
                                    fmt_usd(cs.total_instance_cost_usd),
                                    fmt_usd(cs.total_net_cash_usd),
                                    fmt_usd(cs.total_deployed_api_equiv_usd)
                                ),
                                p.ink_on(p.accent, p.panel),
                            );
                        } else {
                            ui.add_space(3.0);
                            ui.label(
                                RichText::new(
                                    "No manual cloud credit accounts or deployed GPU instances registered.",
                                )
                                .size(11.0)
                                .color(p.muted),
                            );
                        }
                    }
                })
                .response
                .rect
                .height()
            })
            .inner
        },
        |ui, ctrl| {
            // Right card: Local Machine Hardware & Actual Local Usage (ACTUAL ONLY)
            show_section_card(ui, p, Some(p.teal), |ui| {
                if infra_min_h > 0.0 {
                    ui.set_min_height(infra_min_h);
                }
                ui.vertical(|ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            design::semibold("Local Hardware Usage", theme::SUBHEADING_TEXT)
                                .color(p.text),
                        );
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if frameless_link(ui, "Inspect Local Hardware →", p.teal, p) {
                                ctrl.econ_tab = EconomicsSubTab::LocalRig;
                            }
                        });
                    });
                    ui.add_space(6.0);
                    let hw = &ctrl.local_hw;
                    let label_has_ram = hw
                        .recommended_rig_label
                        .to_ascii_uppercase()
                        .contains("GB RAM")
                        || hw
                            .recommended_rig_label
                            .split(|c: char| !c.is_ascii_alphanumeric())
                            .any(|tok| tok.eq_ignore_ascii_case("RAM"));
                    let rig_summary = if label_has_ram || hw.ram_total_gb <= 0.0 {
                        format!(
                            "{} · {:.0}W ({}/hr)",
                            hw.recommended_rig_label,
                            ctrl.config.local_hosting.load_watts,
                            fmt_usd_rate(ctrl.config.local_hosting.hourly_power_usd())
                        )
                    } else {
                        format!(
                            "{} · {:.1} GB RAM · {:.0}W ({}/hr)",
                            hw.recommended_rig_label,
                            hw.ram_total_gb,
                            ctrl.config.local_hosting.load_watts,
                            fmt_usd_rate(ctrl.config.local_hosting.hourly_power_usd())
                        )
                    };
                    ui.label(
                        RichText::new(rig_summary)
                            .size(11.0)
                            .color(p.ink_on(p.teal, p.panel)),
                    );
                    ui.add_space(3.0);
                    if ls.calls == 0 {
                        mono_label(ui, "Idle in scope · 0 calls · 0 tok", p.muted);
                    } else {
                        let speed_suffix =
                            fmt_tok_s(ls.avg_measured_decode_tok_s, ls.effective_output_tok_s)
                                .map(|s| format!(" · {s}"))
                                .unwrap_or_default();
                        mono_label(
                            ui,
                            format!(
                                "Actual local usage: {} tok ({} {}) · {:.2}h{speed_suffix}",
                                compact_tokens(ls.total_tokens),
                                fmt_int(ls.calls),
                                plural(ls.calls, "call", "calls"),
                                ls.billed_hours
                            ),
                            p.text,
                        );
                        mono_label(
                            ui,
                            format!(
                                "Electricity: {} · Hypothetical API: ~{} (saved {})",
                                fmt_usd(ls.actual_power_usd),
                                fmt_usd(ls.hypothetical_api_usd),
                                fmt_usd(ls.savings_vs_api_usd)
                            ),
                            p.ink_on(p.green, p.panel),
                        );
                    }
                })
                .response
                .rect
                .height()
            })
            .inner
        },
    );
    if two_col {
        let target_h = left_h.max(right_h).ceil();
        if (target_h - stored_infra_h).abs() > 1.0 {
            let _ = design::update_layout_height_bounded(ui.ctx(), infra_row_h_id, target_h);
        }
    }
}

// ── Pillar 2: Google Colab CLI Runtimes, Cloud Credit Accounts & Deployed Cloud LLM Instances ──

fn show_econ_colab_section(
    ui: &mut Ui,
    ctrl: &mut TrackerController,
    r: &TrackerRollup,
    p: theme::Palette,
) -> bool {
    let mut changed = false;
    let colab = &r.colab_summary;

    show_section_card(ui, p, Some(p.blue), |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 7.0;
            badge(ui, BillingMode::ColabCompute.short_badge(), p.blue, p);
            ui.label(
                design::semibold(
                    "Google Colab CLI — Live Compute Units & GPU / TPU Runtimes",
                    theme::SUBHEADING_TEXT,
                )
                .color(p.text),
            );
            if let Some(email) = &colab.live_account_email {
                badge(ui, email, p.teal, p);
            }
            if let Some(plan_lbl) = &colab.plan_label {
                if !plan_lbl.eq_ignore_ascii_case("google colab cli") {
                    let plan_badge = match colab.plan_monthly_usd {
                        Some(m) if m > 0.0 => format!("{plan_lbl} ({}/mo)", fmt_usd_short(m)),
                        Some(_) => format!("{plan_lbl} ($0/mo)"),
                        None => plan_lbl.clone(),
                    };
                    badge(ui, &plan_badge, p.purple, p);
                }
            }
            let colab_is_free = colab.plan_monthly_usd.is_some_and(|m| m <= 0.0);
            if let Some(bal) = colab.live_balance_cu {
                let bal_tone = colab_cu_balance_tone(bal, colab_is_free, p);
                let bal_txt = match colab.included_monthly_cu.filter(|&v| v > 0.0) {
                    Some(inc) => format!("{bal:.1} / {inc:.0} CU left"),
                    None => format!("{bal:.1} CU left"),
                };
                badge(ui, &bal_txt, bal_tone, p);
            } else if let Some(live) = &ctrl.colab_live {
                let (lbl, tone) = colab_live_status_badge(live, p);
                badge(ui, lbl, tone, p).on_hover_text(&live.status_summary);
            } else if ctrl.has_colab_workspace() {
                let (lbl, tone, tip) = colab_unprobed_status_badge(ctrl, p);
                badge(ui, lbl, tone, p).on_hover_text(tip);
            }
            if let Some(rate) = colab.live_consumption_rate_hourly.filter(|&v| v > 0.0) {
                badge(ui, &format!("{rate:.2} CU/hr live"), p.teal, p);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ctrl.has_colab_workspace()
                    && theme::tinted_btn(ui, "Refresh Colab usage", p.blue)
                        .on_hover_text("Re-query `colab whoami` and `colab usage` in background")
                        .clicked()
                {
                    ctrl.refresh_live_plans();
                }
            });
        });
        ui.label(
            RichText::new(
                "Tracks remote Google Colab GPU (T4, L4, G4, A100, H100) and TPU (v5e-1, v6e-1) inference routed over google-colab-cli strictly separately from host workstation specs and manual cloud GPU instances.",
            )
            .size(11.0)
            .color(p.muted),
        );
        ui.add_space(8.0);

        // Compact plan tier, CU valuation & runtime hours controls (persisted in EconomicsConfig)
        const COLAB_PLAN_CHOICES: &[(&str, &str)] = &[
            ("", "Auto / Live (no plan price assumed)"),
            ("free", "Google Colab Free ($0 · 0 CU)"),
            ("payg", "Colab Pay As You Go (prepaid CU)"),
            ("pro", "Colab Pro ($9.99/mo · 100 CU)"),
            ("pro_plus", "Colab Pro+ ($49.99/mo · 500 CU)"),
            ("ai_pro", "Google AI Pro ($19.99/mo · 200 CCU + $10 API)"),
            ("ai_ultra_5x", "Google AI Ultra 5x ($124.99/mo · 1,000 CCU + $40 API)"),
            ("ai_ultra", "Google AI Ultra 20x ($199.99/mo · 2,000 CCU + $100 API)"),
            ("enterprise", "Colab Enterprise"),
        ];
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 5.0);
            ui.label(RichText::new("Colab Plan:").size(11.0).color(p.muted));
            let cur_slug = ctrl.config.colab_hosting.plan_slug.trim().to_ascii_lowercase();
            let cur_label = COLAB_PLAN_CHOICES
                .iter()
                .find(|(slug, _)| *slug == cur_slug)
                .map(|(_, lbl)| *lbl)
                .unwrap_or("Auto / Live (no plan price assumed)");
            egui::ComboBox::from_id_salt("colab-plan-tier-picker")
                .selected_text(RichText::new(cur_label).size(11.0))
                .width(235.0)
                .show_ui(ui, |ui| {
                    for &(slug, lbl) in COLAB_PLAN_CHOICES {
                        if ui.selectable_label(cur_slug == slug, lbl).clicked() {
                            ctrl.config.colab_hosting.plan_slug = slug.to_owned();
                            changed = true;
                        }
                    }
                });
            ui.label(RichText::new("Valuation:").size(11.0).color(p.muted));
            let val_resp = ui
                .add(
                    egui::DragValue::new(&mut ctrl.config.colab_hosting.usd_per_cu)
                        .speed(0.005)
                        .range(0.0..=5.0)
                        .prefix("$")
                        .suffix("/CU")
                        .fixed_decimals(2),
                )
                .on_hover_text(
                    "Reference USD per Compute Unit (published PAYG rate is ~$0.10/CU = $9.99 / 100 CU).",
                );
            if drag_value_committed(ui, &val_resp) {
                changed = true;
            }
            ui.separator();
            ui.label(RichText::new("Runtime Hours:").size(11.0).color(p.muted));
            if ui
                .selectable_label(
                    !ctrl.config.colab_hosting.use_manual_hours,
                    format!("Auto ({:.2}h)", colab.active_hours),
                )
                .clicked()
            {
                ctrl.config.colab_hosting.use_manual_hours = false;
                changed = true;
            }
            if ui
                .selectable_label(ctrl.config.colab_hosting.use_manual_hours, "Manual")
                .clicked()
            {
                ctrl.config.colab_hosting.use_manual_hours = true;
                changed = true;
            }
            if ctrl.config.colab_hosting.use_manual_hours {
                let hrs_resp = ui.add(
                    egui::DragValue::new(&mut ctrl.config.colab_hosting.manual_runtime_hours)
                        .speed(0.25)
                        .range(0.0..=100_000.0)
                        .suffix(" h")
                        .fixed_decimals(1),
                );
                if drag_value_committed(ui, &hrs_resp) {
                    changed = true;
                }
            }
        });

        ui.add_space(10.0);

        let overall_speed = fmt_tok_s(colab.avg_measured_decode_tok_s, colab.effective_output_tok_s);
        let cache_pct = colab
            .cache_hit_ratio()
            .map(|ratio| format!("{:.1}% cache", ratio * 100.0))
            .unwrap_or_else(|| "cache —".to_owned());
        let speed_sub = overall_speed
            .as_deref()
            .map(|s| format!(" · {s}"))
            .unwrap_or_default();
        let colab_is_free = colab.plan_monthly_usd.is_some_and(|m| m <= 0.0);
        let (bal_val, bal_sub, bal_tone) = if let Some(bal) = colab.live_balance_cu {
            let rate_str = colab
                .live_consumption_rate_hourly
                .filter(|&v| v > 0.0)
                .map(|rate| format!("{rate:.2} CU/hr · ~{:.1}h left", bal / rate))
                .unwrap_or_else(|| {
                    colab
                        .live_active_assignments
                        .map(|n| format!("{n} active runtime{}", if n == 1 { "" } else { "s" }))
                        .unwrap_or_else(|| "Live via colab usage".to_owned())
                });
            (
                format!("{bal:.1} CU"),
                rate_str,
                colab_cu_balance_tone(bal, colab_is_free, p),
            )
        } else {
            let sub = if let Some(live) = &ctrl.colab_live {
                if !live.cli_available {
                    "Colab CLI not installed · run `ai-personas colab install-cli`".to_owned()
                } else if live.connected {
                    "CU balance unavailable (signed in; retry `Refresh Colab usage`)".to_owned()
                } else {
                    live.status_summary.clone()
                }
            } else if ctrl.has_colab_workspace() {
                let (lbl, _, _) = colab_unprobed_status_badge(ctrl, p);
                lbl.to_owned()
            } else {
                "No Colab workspaces detected yet".to_owned()
            };
            ("—".to_owned(), sub, p.muted)
        };
        let compute_note = if colab.elapsed_ms_total > 0 {
            format!(" · {} compute", fmt_duration_ms(colab.elapsed_ms_total))
        } else {
            String::new()
        };
        let cu_sub = if colab.plan_monthly_usd.is_some_and(|m| m <= 0.0) {
            format!("{:.2}h{compute_note} · $0 Free tier", colab.billed_hours)
        } else {
            format!(
                "{:.2}h{compute_note} · ~{} @ {}/CU",
                colab.billed_hours,
                fmt_usd(colab.estimated_cu_cost_usd),
                fmt_usd_rate(ctrl.config.colab_hosting.effective_usd_per_cu()),
            )
        };
        let hyp_sub = if colab.total_tokens > 0 {
            let cache_note = if colab.net_cache_savings_usd > 0.0001 {
                format!(
                    " (incl. ~{} net cache savings)",
                    fmt_usd(colab.net_cache_savings_usd)
                )
            } else {
                String::new()
            };
            let cu_minus_api = colab.estimated_cu_cost_usd - colab.hypothetical_api_usd;
            let vs_api = if colab.hypothetical_api_usd > 1e-6 {
                let pct = (cu_minus_api.abs() / colab.hypothetical_api_usd) * 100.0;
                if cu_minus_api > 1e-6 {
                    format!(
                        "+{} (~{pct:.0}% above API)",
                        fmt_usd_compact_delta(cu_minus_api)
                    )
                } else if cu_minus_api < -1e-6 {
                    format!(
                        "-{} (~{pct:.0}% below API)",
                        fmt_usd_compact_delta(-cu_minus_api)
                    )
                } else {
                    "~parity with API".to_owned()
                }
            } else {
                "API equiv. unavailable".to_owned()
            };
            format!(
                "Est. CU vs API: {vs_api} · {}{cache_note}",
                colab
                    .effective_usd_per_m_tokens
                    .map(|e| format!("{}/1M tok", fmt_usd(e)))
                    .unwrap_or_else(|| "—".to_owned()),
            )
        } else {
            "Commercial API equivalent of Colab tokens".to_owned()
        };
        let kpi_tiles = [
            ("LIVE CU BALANCE", bal_val, bal_sub, bal_tone),
            (
                "COLAB TOKENS & SPEED",
                format!("{} tok", compact_tokens(colab.total_tokens)),
                format!(
                    "{} {} · {} in ({cache_pct}) · {} out{speed_sub}",
                    fmt_int(colab.calls),
                    plural(colab.calls, "call", "calls"),
                    compact_tokens(colab.input_tokens),
                    compact_tokens(colab.output_tokens),
                ),
                if colab.total_tokens > 0 { p.blue } else { p.muted },
            ),
            (
                "EST. COMPUTE UNITS",
                format!("~{:.2} CU", colab.estimated_cu_burned),
                cu_sub,
                if colab.estimated_cu_burned > 0.005 {
                    p.teal
                } else {
                    p.muted
                },
            ),
            (
                "EST. API EQUIV.",
                if colab.total_tokens > 0 {
                    format!("~{}", fmt_usd(colab.hypothetical_api_usd))
                } else {
                    "—".to_owned()
                },
                hyp_sub,
                if colab.hypothetical_api_usd > 0.0 {
                    p.accent
                } else {
                    p.muted
                },
            ),
        ];
        show_kpi_grid_4(ui, &kpi_tiles, 16.0, p);

        // Receipts carry account balance snapshots; a drop larger than the active-inference
        // estimate means the VM was billing while idle or hung (no auto-stop, crashed runs).
        if let (Some(delta), Some(first), Some(last)) = (
            colab.observed_cu_delta,
            colab.cu_balance_first,
            colab.cu_balance_last,
        ) {
            let idle_cu = delta - colab.estimated_cu_burned;
            if idle_cu > 0.25 {
                ui.add_space(8.0);
                show_plinth_callout(
                    ui,
                    &format!(
                        "~{idle_cu:.2} CU billed outside active inference ({first:.1} → {last:.1} CU across receipts)"
                    ),
                    true,
                    11.5,
                    &format!(
                        "The account balance fell {delta:.2} CU while personas were calling this runtime, but active inference accounts for only ~{:.2} CU. The rest was idle or stalled VM time. Stop the Colab runtime when work pauses, or enable auto-stop on exit in Connection settings.",
                        colab.estimated_cu_burned
                    ),
                    p,
                );
            }
        }

        ui.add_space(10.0);

        if colab.runtimes.is_empty() {
            show_plinth_callout(
                ui,
                "No Google Colab GPU / TPU calls recorded in this scope yet.",
                true,
                11.5,
                "Connect a workspace via New workspace → Google Colab (or `ai-personas neural init --colab --colab-gpu a100`) to inspect per-accelerator GPU/TPU runtime cards, live Compute Unit burn, decode tok/s, and commercial API savings here.",
                p,
            );
        } else {
            design::divider_h(ui);
            ui.add_space(8.0);
            ui.label(design::caption("OBSERVED COLAB GPU & TPU RUNTIMES", p.muted));
            ui.add_space(4.0);
            for (rt_idx, rt) in colab.runtimes.iter().enumerate() {
                if rt_idx > 0 {
                    design::divider_h(ui);
                }
                let kind =
                    RemoteAcceleratorKind::from_variant_and_name(&rt.variant, &rt.accelerator);
                let kind_tone = match kind {
                    RemoteAcceleratorKind::NvidiaGpu => p.blue,
                    RemoteAcceleratorKind::GoogleTpu => p.purple,
                    RemoteAcceleratorKind::CloudCpu => p.teal,
                };
                let accel_headline = format_colab_accelerator_headline(
                    kind,
                    &rt.accelerator,
                    rt.high_mem,
                    rt.memory_gb,
                );
                let tier_badge = remote_hardware_tier_badge(kind, &rt.accelerator, rt.high_mem);
                let mem_spec = format_colab_memory_spec(
                    kind,
                    &rt.accelerator,
                    rt.memory_gb,
                    rt.system_ram_gb,
                );
                let rt_speed = fmt_tok_s(rt.avg_measured_decode_tok_s, rt.effective_output_tok_s);
                let rt_cache = rt
                    .cache_hit_ratio()
                    .map(|ratio| format!("{:.0}% cache", ratio * 100.0))
                    .unwrap_or_else(|| "cache —".to_owned());

                egui::Frame::new()
                    .fill(Color32::TRANSPARENT)
                    .stroke(Stroke::NONE)
                    .inner_margin(egui::Margin::symmetric(4, 10))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 7.0;
                            badge(ui, kind.short_badge(), kind_tone, p);
                            ui.label(design::semibold(&accel_headline, 12.5_f32).color(p.text));
                            badge(ui, tier_badge, p.muted, p);
                            badge(ui, &mem_spec, p.teal, p);
                            badge(ui, &rt.engine, p.accent, p);
                            if let Some(bridge) = &rt.bridge_kind {
                                let bridge_lbl = match bridge.as_str() {
                                    "ssh_tunnel" => "SSH Tunnel",
                                    "kernel_proxy" => "Kernel Proxy",
                                    other => other,
                                };
                                badge(ui, bridge_lbl, p.muted, p);
                            }
                            if let Some(spd) = &rt_speed {
                                badge(ui, spd, p.green, p);
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                let rate_lbl = if rt.cu_rate_is_live {
                                    format!("{:.2} CU/hr live", rt.cu_rate_per_hour)
                                } else {
                                    format!("~{:.2} CU/hr ref", rt.cu_rate_per_hour)
                                };
                                badge(
                                    ui,
                                    &rate_lbl,
                                    if rt.cu_rate_is_live { p.blue } else { p.muted },
                                    p,
                                );
                            });
                        });
                        if let Some(gpu_nm) = &rt.gpu_name {
                            ui.add_space(3.0);
                            mono_label(ui, format!("Reported device: {gpu_nm}"), p.muted);
                        }
                        ui.add_space(8.0);
                        let rt_compute_note = if rt.elapsed_ms_total > 0 {
                            format!(" · {} compute", fmt_duration_ms(rt.elapsed_ms_total))
                        } else {
                            String::new()
                        };
                        let tiles = [
                            (
                                "COMPUTE UNITS & COST",
                                format!("~{:.2} CU", rt.estimated_cu_burned),
                                format!(
                                    "{:.2}h × {:.2} CU/h · ~{}{rt_compute_note}",
                                    rt.active_hours,
                                    rt.cu_rate_per_hour,
                                    fmt_usd(rt.estimated_cu_cost_usd),
                                ),
                                kind_tone,
                            ),
                            (
                                "ACTUAL COLAB TOKENS",
                                format!("{} tok", compact_tokens(rt.total_tokens)),
                                format!(
                                    "{} {} · {} in ({rt_cache}) · {} out",
                                    fmt_int(rt.calls),
                                    plural(rt.calls, "call", "calls"),
                                    compact_tokens(rt.input_tokens),
                                    compact_tokens(rt.output_tokens),
                                ),
                                p.teal,
                            ),
                            (
                                "EST. API EQUIV.",
                                if rt.total_tokens > 0 {
                                    format!("~{}", fmt_usd(rt.hypothetical_api_usd))
                                } else {
                                    "—".to_owned()
                                },
                                {
                                    let diff = rt.estimated_cu_cost_usd - rt.hypothetical_api_usd;
                                    if rt.hypothetical_api_usd > 1e-6 {
                                        let pct = (diff.abs() / rt.hypothetical_api_usd) * 100.0;
                                        if diff > 1e-6 {
                                            format!(
                                                "Est. CU vs API: +{} (~{pct:.0}% above API)",
                                                fmt_usd_compact_delta(diff)
                                            )
                                        } else if diff < -1e-6 {
                                            format!(
                                                "Est. CU vs API: -{} (~{pct:.0}% below API)",
                                                fmt_usd_compact_delta(-diff)
                                            )
                                        } else {
                                            "Est. CU vs API: ~parity".to_owned()
                                        }
                                    } else {
                                        "API equiv. unavailable".to_owned()
                                    }
                                },
                                p.accent,
                            ),
                            (
                                "MODELS & SESSIONS",
                                format!(
                                    "{} model{}",
                                    rt.models_observed.len(),
                                    if rt.models_observed.len() == 1 { "" } else { "s" }
                                ),
                                {
                                    let models = rt.models_observed.join(", ");
                                    if rt.session_names.is_empty() {
                                        models
                                    } else if models.is_empty() {
                                        format!("session: {}", rt.session_names.join(", "))
                                    } else {
                                        format!("{models} · session: {}", rt.session_names.join(", "))
                                    }
                                },
                                p.muted,
                            ),
                        ];
                        show_kpi_grid_4(ui, &tiles, 15.0, p);
                    });
            }
        }

        // Reference Colab GPU / TPU Accelerator Catalog (T4, L4, G4, A100 40GB/80GB, H100, TPU v5e-1, TPU v6e-1, CPU)
        ui.add_space(6.0);
        egui::CollapsingHeader::new(
            RichText::new(format!(
                "Colab Accelerator Reference Rates ({} GPU / TPU / CPU tiers)",
                COLAB_ACCELERATOR_PRESETS.len()
            ))
            .monospace()
            .size(11.0)
            .color(p.muted),
        )
        .id_salt("colab-accelerator-presets-ref")
        .default_open(colab.runtimes.is_empty() && ctrl.has_colab_workspace())
        .show(ui, |ui| {
            ui.add_space(4.0);
            let avail_w = ui.available_width().max(260.0);
            let usd_per_cu = ctrl.config.colab_hosting.effective_usd_per_cu();
            let gap_x = 6.0_f32;
            // Pre-build rows explicitly so framed badges always wrap cleanly within `avail_w`
            // (preventing horizontal blowout of sibling cards in the scroll area).
            type ColabPresetBadge = (usize, String, Color32, RemoteAcceleratorKind, f64);
            let mut rows: Vec<Vec<ColabPresetBadge>> = Vec::new();
            let mut cur_row = Vec::new();
            let mut cur_w = 0.0_f32;
            for (idx, preset) in COLAB_ACCELERATOR_PRESETS.iter().enumerate() {
                let kind =
                    RemoteAcceleratorKind::from_variant_and_name(preset.variant, preset.code);
                let tone = match kind {
                    RemoteAcceleratorKind::NvidiaGpu => p.blue,
                    RemoteAcceleratorKind::GoogleTpu => p.purple,
                    RemoteAcceleratorKind::CloudCpu => p.teal,
                };
                let est_hr_usd = preset.ref_cu_per_hour * usd_per_cu;
                let chip_text = format!(
                    "{} · ~{:.2} CU/h ({}/h)",
                    preset.label,
                    preset.ref_cu_per_hour,
                    fmt_usd_rate(est_hr_usd)
                );
                let est_w = ui
                    .painter()
                    .layout_no_wrap(
                        chip_text.clone(),
                        egui::FontId::new(11.0, theme::font_mono_bold()),
                        p.text,
                    )
                    .size()
                    .x
                    + 18.0;
                if !cur_row.is_empty() && cur_w + gap_x + est_w > avail_w {
                    rows.push(std::mem::take(&mut cur_row));
                    cur_w = 0.0;
                }
                if !cur_row.is_empty() {
                    cur_w += gap_x;
                }
                cur_w += est_w;
                cur_row.push((idx, chip_text, tone, kind, est_hr_usd));
            }
            if !cur_row.is_empty() {
                rows.push(cur_row);
            }
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 5.0;
                for row in rows {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap_x;
                        for (idx, chip_text, tone, kind, est_hr_usd) in row {
                            let preset = &COLAB_ACCELERATOR_PRESETS[idx];
                            badge(ui, &chip_text, tone, p).on_hover_ui(move |ui| {
                                ui.label(format!(
                                    "{} ({})\nAccelerator memory: {}\nReference burn rate: ~{:.2} CU/hr (~{}/hr @ {}/CU)",
                                    preset.label,
                                    kind.label(),
                                    format_colab_memory_spec(
                                        kind,
                                        preset.code,
                                        (preset.memory_gb > 0.0).then_some(preset.memory_gb),
                                        Some(preset.system_ram_gb),
                                    ),
                                    preset.ref_cu_per_hour,
                                    fmt_usd_rate(est_hr_usd),
                                    fmt_usd_rate(usd_per_cu),
                                ));
                            });
                        }
                    });
                }
            });
        });
    });

    changed
}

fn show_econ_cloud_pillar(
    ui: &mut Ui,
    ctrl: &mut TrackerController,
    r: &TrackerRollup,
    p: theme::Palette,
) -> bool {
    let mut changed = false;
    let cs = &r.cloud_summary;

    // ── Section 1: Google Colab CLI — Live Compute Units & GPU/TPU Runtimes ──
    if show_econ_colab_section(ui, ctrl, r, p) {
        changed = true;
    }
    ui.add_space(10.0);

    // ── Section 2: Where Your Cloud Credits Live & How Much Is Used ──
    show_section_card(ui, p, Some(p.green), |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                design::semibold("Cloud Credit Accounts", theme::SUBHEADING_TEXT).color(p.text),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                badge(
                    ui,
                    "Per-account burn: 1st Claimed Grant → 2nd Purchased → 3rd Cash",
                    p.muted,
                    p,
                );
            });
        });
        ui.label(
            RichText::new(
                "Track each cloud provider account where you have claimed free credits or purchased prepaid balances. Deployed LLM instances below automatically burn credits from their own cloud account.",
            )
            .size(11.0)
            .color(p.muted),
        );
        ui.add_space(8.0);

        if ctrl.config.cloud_hosting.credit_sources.is_empty() {
            show_plinth_callout(
                ui,
                "No cloud credit accounts added yet.",
                true,
                12.0,
                "Add the cloud account(s) where you hold free trial/grant credits or prepaid GPU balances below.",
                p,
            );
            ui.add_space(8.0);
        } else {
            let mut remove_idx: Option<usize> = None;
            let alloc_map: HashMap<&str, &CreditBurnAllocation> = cs
                .allocations
                .iter()
                .map(|a| (a.source_id.as_str(), a))
                .collect();

            for (idx, src) in ctrl
                .config
                .cloud_hosting
                .credit_sources
                .iter_mut()
                .enumerate()
            {
                if idx > 0 {
                    design::divider_h(ui);
                }
                let tone = match src.kind {
                    CreditKind::ClaimedFree => p.green,
                    CreditKind::PurchasedPrepaid => p.blue,
                };
                let alloc = alloc_map.get(src.id.as_str()).copied();
                egui::Frame::new()
                    .fill(Color32::TRANSPARENT)
                    .stroke(Stroke::NONE)
                    .inner_margin(egui::Margin::symmetric(4, 8))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 7.0;
                            if ui.checkbox(&mut src.enabled, "").changed() {
                                changed = true;
                            }
                            badge(ui, src.kind.burn_order_label(), tone, p);
                            ui.label(
                                design::semibold(&src.account_name, 12.0_f32)
                                    .color(if src.enabled { p.text } else { p.muted }),
                            );
                            ui.label(
                                RichText::new(format!("— {}", src.label))
                                    .size(11.0)
                                    .color(p.muted),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if remove_x_btn(ui, "Remove this credit account", p) {
                                    remove_idx = Some(idx);
                                }
                                let amt_resp = ui.add(
                                    egui::DragValue::new(&mut src.amount_usd)
                                        .speed(1.0)
                                        .range(0.0..=1_000_000.0)
                                        .prefix("$")
                                        .fixed_decimals(2),
                                );
                                if drag_value_committed(ui, &amt_resp) {
                                    changed = true;
                                }
                                if let Some(a) = alloc {
                                    let status = if a.used_usd > 0.001 {
                                        format!(
                                            "Used {} · {} left",
                                            fmt_usd(a.used_usd),
                                            fmt_usd(a.remaining_usd)
                                        )
                                    } else {
                                        format!("Unused · {} left", fmt_usd(a.remaining_usd))
                                    };
                                    ui.label(
                                        RichText::new(status)
                                            .monospace()
                                            .size(11.0)
                                            .color(if a.used_usd > 0.001 {
                                                p.ink_on(tone, p.panel)
                                            } else {
                                                p.muted
                                            }),
                                    );
                                }
                            });
                        });
                        if let Some(a) = alloc {
                            if a.original_usd > 0.0 {
                                ui.add_space(4.0);
                                let bw = ui.available_width().max(60.0);
                                let (br, _) =
                                    ui.allocate_exact_size(vec2(bw, 5.0), Sense::hover());
                                ui.painter()
                                    .rect_filled(br, CornerRadius::same(2), p.plinth);
                                let used_frac =
                                    (a.used_usd / a.original_usd).clamp(0.0, 1.0) as f32;
                                if used_frac > 0.0 {
                                    ui.painter().rect_filled(
                                        Rect::from_min_size(
                                            br.min,
                                            vec2((br.width() * used_frac).max(3.0), br.height()),
                                        ),
                                        CornerRadius::same(2),
                                        tone,
                                    );
                                }
                            }
                        }
                    });
            }
            if let Some(idx) = remove_idx {
                ctrl.config.cloud_hosting.credit_sources.remove(idx);
                changed = true;
            }
            ui.add_space(6.0);
            design::divider_h(ui);
            ui.add_space(6.0);
        }

        // Quick-add cloud credit templates + Custom form
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 5.0);
            ui.label(RichText::new("Add credit account:").size(11.0).color(p.muted));
            for &(acct, lbl, kind, amt) in CLOUD_CREDIT_TEMPLATES {
                let kcol = match kind {
                    CreditKind::ClaimedFree => p.green,
                    CreditKind::PurchasedPrepaid => p.blue,
                };
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(format!(
                                "+ {acct} ({} · {})",
                                fmt_usd_short(amt),
                                kind.short_label()
                            ))
                            .size(11.0)
                            .color(p.text),
                        )
                        .fill(p.field)
                        .stroke(Stroke::new(0.75_f32, kcol.gamma_multiply(0.5)))
                        .corner_radius(CornerRadius::same(6)),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    let id = format!(
                        "cr-{}-{}",
                        now_unix(),
                        ctrl.config.cloud_hosting.credit_sources.len()
                    );
                    ctrl.config
                        .cloud_hosting
                        .credit_sources
                        .push(CloudCreditSource {
                            id,
                            account_name: acct.to_owned(),
                            label: lbl.to_owned(),
                            kind,
                            amount_usd: amt,
                            enabled: true,
                        });
                    changed = true;
                }
            }
            let add_btn_fill = p.panel.lerp_to_gamma(p.accent, 0.12);
            if ui
                .add(
                    egui::Button::new(
                        RichText::new(if ctrl.adding_credit_source {
                            "Close form"
                        } else {
                            "+ Custom credit account…"
                        })
                        .size(11.0)
                        .color(p.ink_on(p.accent, add_btn_fill)),
                    )
                    .fill(add_btn_fill)
                    .stroke(Stroke::new(0.8_f32, p.accent.gamma_multiply(0.55)))
                    .corner_radius(CornerRadius::same(6)),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .clicked()
            {
                ctrl.adding_credit_source = !ctrl.adding_credit_source;
            }
        });

        if ctrl.adding_credit_source {
            ui.add_space(6.0);
            egui::Frame::new()
                .fill(p.field)
                .stroke(Stroke::new(0.9_f32, p.accent))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(7.0, 5.0);
                        ui.label(RichText::new("Account:").size(11.0).color(p.muted));
                        ui.add(
                            egui::TextEdit::singleline(&mut ctrl.new_credit_account)
                                .hint_text("e.g. Modal · personal, GCP · ml")
                                .desired_width(185.0),
                        );
                        ui.label(RichText::new("Grant / Note:").size(11.0).color(p.muted));
                        ui.add(
                            egui::TextEdit::singleline(&mut ctrl.new_credit_label)
                                .hint_text("e.g. Free Trial, Prepaid Top-Up")
                                .desired_width(165.0),
                        );
                        if ui
                            .selectable_label(
                                ctrl.new_credit_kind == CreditKind::ClaimedFree,
                                "Claimed Free",
                            )
                            .clicked()
                        {
                            ctrl.new_credit_kind = CreditKind::ClaimedFree;
                        }
                        if ui
                            .selectable_label(
                                ctrl.new_credit_kind == CreditKind::PurchasedPrepaid,
                                "Purchased",
                            )
                            .clicked()
                        {
                            ctrl.new_credit_kind = CreditKind::PurchasedPrepaid;
                        }
                        ui.label(RichText::new("$").size(11.0).color(p.muted));
                        ui.add(
                            egui::TextEdit::singleline(&mut ctrl.new_credit_amount_str)
                                .desired_width(64.0),
                        );
                        if theme::primary_btn(ui, "Add").clicked() {
                            let amt = ctrl
                                .new_credit_amount_str
                                .trim()
                                .parse::<f64>()
                                .unwrap_or(0.0)
                                .max(0.0);
                            if amt > 0.0 {
                                let acct = if ctrl.new_credit_account.trim().is_empty() {
                                    "Custom Cloud Account".to_owned()
                                } else {
                                    ctrl.new_credit_account.trim().to_owned()
                                };
                                let lbl = if ctrl.new_credit_label.trim().is_empty() {
                                    ctrl.new_credit_kind.short_label().to_owned()
                                } else {
                                    ctrl.new_credit_label.trim().to_owned()
                                };
                                let id = format!(
                                    "cr-{}-{}",
                                    now_unix(),
                                    ctrl.config.cloud_hosting.credit_sources.len()
                                );
                                ctrl.config
                                    .cloud_hosting
                                    .credit_sources
                                    .push(CloudCreditSource {
                                        id,
                                        account_name: acct,
                                        label: lbl,
                                        kind: ctrl.new_credit_kind,
                                        amount_usd: amt,
                                        enabled: true,
                                    });
                                ctrl.new_credit_account.clear();
                                ctrl.new_credit_label.clear();
                                ctrl.adding_credit_source = false;
                                changed = true;
                            }
                        }
                    });
                });
        }

        if cs.total_credit_pool_usd > 0.0 || cs.total_instance_cost_usd > 0.0 {
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                legend_dot(
                    ui,
                    &format!(
                        "Claimed used {} ({} left)",
                        fmt_usd(cs.claimed_used_usd),
                        fmt_usd(cs.claimed_remaining_usd)
                    ),
                    p.green,
                    p,
                );
                legend_dot(
                    ui,
                    &format!(
                        "Purchased used {} ({} left)",
                        fmt_usd(cs.purchased_used_usd),
                        fmt_usd(cs.purchased_remaining_usd)
                    ),
                    p.blue,
                    p,
                );
                legend_dot(
                    ui,
                    &format!("Net cash out-of-pocket {}", fmt_usd(cs.total_net_cash_usd)),
                    p.coral,
                    p,
                );
            });
        }
    });

    ui.add_space(10.0);

    // ── Section B: Deployed Cloud LLM API Instances (Actual Token Volume, Instance Cost & Hypothetical API Price) ──
    show_section_card(ui, p, Some(p.blue), |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                design::semibold("Deployed LLM API Instances", theme::SUBHEADING_TEXT)
                    .color(p.text),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let btn_lbl = if ctrl.adding_cloud_instance {
                    "Close form"
                } else {
                    "+ Register Deployed Cloud LLM"
                };
                if theme::primary_btn(ui, btn_lbl).clicked() {
                    ctrl.adding_cloud_instance = !ctrl.adding_cloud_instance;
                    if ctrl.adding_cloud_instance && ctrl.new_inst_account.trim().is_empty() {
                        if let Some(first_cr) = ctrl.config.cloud_hosting.credit_sources.first() {
                            ctrl.new_inst_account = first_cr.account_name.clone();
                        }
                    }
                }
            });
        });
        ui.label(
            RichText::new(
                "Register each LLM API instance you actually deployed on a cloud VM/GPU. Each instance burns ONLY its own cloud account's credits and tracks ONLY actual calls routed to that deployment.",
            )
            .size(11.0)
            .color(p.muted),
        );
        ui.add_space(8.0);

        // Inline "+ Register Deployed Cloud LLM" Form
        if ctrl.adding_cloud_instance {
            egui::Frame::new()
                .fill(p.field)
                .stroke(Stroke::new(0.95_f32, p.accent))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(egui::Margin::symmetric(11, 9))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = vec2(5.0, 5.0);
                        ui.label(RichText::new("GPU Presets:").size(11.0).color(p.muted));
                        for &(gpu, hr) in CLOUD_GPU_PRESETS {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new(format!("{gpu} (${hr:.2}/h)")).size(11.0),
                                    )
                                    .fill(p.panel)
                                    .stroke(Stroke::new(0.75_f32, p.border))
                                    .corner_radius(CornerRadius::same(6)),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                ctrl.new_inst_gpu = gpu.to_owned();
                                ctrl.new_inst_hourly_str = format!("{hr:.2}");
                            }
                        }
                    });
                    ui.add_space(6.0);
                    let credit_accts: Vec<String> = ctrl
                        .config
                        .cloud_hosting
                        .credit_sources
                        .iter()
                        .map(|s| s.account_name.clone())
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect();
                    let mut save_inst = false;
                    responsive_two_col(
                        ui,
                        680.0,
                        |ui| {
                            // Left column: Deployment identity & telemetry matcher
                            labeled_text_input(
                                ui,
                                128.0,
                                "Deployment Name",
                                &mut ctrl.new_inst_name,
                                Some("e.g. vllm-qwen3-32b"),
                                p,
                            );
                            ui.add_space(5.0);
                            labeled_text_input(
                                ui,
                                128.0,
                                "GPU Instance",
                                &mut ctrl.new_inst_gpu,
                                None,
                                p,
                            );
                            ui.add_space(5.0);
                            labeled_text_input(
                                ui,
                                128.0,
                                "Match Model / Acct",
                                &mut ctrl.new_inst_match_model,
                                Some("Optional substring (blank = Cloud calls)"),
                                p,
                            );
                        },
                        |ui| {
                            // Right column: Billed Cloud Account, Hourly Rate & Uptime, Save
                            if credit_accts.is_empty() {
                                labeled_text_input(
                                    ui,
                                    126.0,
                                    "Billed Cloud Acct",
                                    &mut ctrl.new_inst_account,
                                    Some("e.g. Google Cloud · personal"),
                                    p,
                                );
                            } else {
                                ui.horizontal(|ui| {
                                    ui.add_sized(
                                        vec2(126.0, 20.0),
                                        egui::Label::new(
                                            RichText::new("Billed Cloud Acct")
                                                .size(12.0)
                                                .color(p.muted),
                                        ),
                                    );
                                    let w = (ui.available_width() - 72.0).max(110.0);
                                    ui.add_sized(
                                        vec2(w, 22.0),
                                        egui::TextEdit::singleline(&mut ctrl.new_inst_account)
                                            .hint_text("Cloud account name"),
                                    );
                                    egui::ComboBox::from_id_salt("pick-credit-acct")
                                        .selected_text(RichText::new("Pick").size(11.0))
                                        .width(58.0)
                                        .show_ui(ui, |ui| {
                                            for a in &credit_accts {
                                                if ui
                                                    .selectable_label(ctrl.new_inst_account == *a, a)
                                                    .clicked()
                                                {
                                                    ctrl.new_inst_account = a.clone();
                                                }
                                            }
                                        });
                                });
                            }
                            ui.add_space(5.0);
                            ui.horizontal_wrapped(|ui| {
                                ui.add_sized(
                                    vec2(126.0, 20.0),
                                    egui::Label::new(
                                        RichText::new("Rate & Uptime").size(12.0).color(p.muted),
                                    ),
                                );
                                ui.label(RichText::new("$").size(12.0).color(p.muted));
                                ui.add_sized(
                                    vec2(58.0, 22.0),
                                    egui::TextEdit::singleline(&mut ctrl.new_inst_hourly_str),
                                );
                                ui.label(RichText::new("/hr   Uptime:").size(12.0).color(p.muted));
                                ui.add_sized(
                                    vec2(56.0, 22.0),
                                    egui::TextEdit::singleline(&mut ctrl.new_inst_hours_str)
                                        .hint_text("0=auto"),
                                );
                                ui.label(RichText::new("h").size(12.0).color(p.muted));
                            });
                            ui.add_space(5.0);
                            ui.horizontal(|ui| {
                                ui.add_space(128.0);
                                if theme::primary_btn(ui, "Save Deployed Instance").clicked() {
                                    save_inst = true;
                                }
                            });
                        },
                    );
                    if save_inst {
                        let name = if ctrl.new_inst_name.trim().is_empty() {
                            format!(
                                "Cloud LLM #{}",
                                ctrl.config.cloud_hosting.deployed_instances.len() + 1
                            )
                        } else {
                            ctrl.new_inst_name.trim().to_owned()
                        };
                        let acct = if ctrl.new_inst_account.trim().is_empty() {
                            "Unassigned Cloud Account".to_owned()
                        } else {
                            ctrl.new_inst_account.trim().to_owned()
                        };
                        let hourly = ctrl
                            .new_inst_hourly_str
                            .trim()
                            .parse::<f64>()
                            .unwrap_or(1.69)
                            .max(0.0);
                        let hrs = ctrl
                            .new_inst_hours_str
                            .trim()
                            .parse::<f64>()
                            .unwrap_or(0.0)
                            .max(0.0);
                        let id = format!(
                            "inst-{}-{}",
                            now_unix(),
                            ctrl.config.cloud_hosting.deployed_instances.len()
                        );
                        ctrl.config
                            .cloud_hosting
                            .deployed_instances
                            .push(CloudDeployedInstance {
                                id,
                                name,
                                gpu_label: ctrl.new_inst_gpu.trim().to_owned(),
                                cloud_account: acct,
                                hourly_usd: hourly,
                                use_manual_hours: hrs > 0.0,
                                manual_uptime_hours: hrs,
                                match_model_or_account: ctrl.new_inst_match_model.trim().to_owned(),
                                enabled: true,
                            });
                        ctrl.new_inst_name.clear();
                        ctrl.new_inst_hours_str = "0".to_owned();
                        ctrl.new_inst_match_model.clear();
                        ctrl.adding_cloud_instance = false;
                        changed = true;
                    }
                });
            ui.add_space(8.0);
        }

        if ctrl.config.cloud_hosting.deployed_instances.is_empty() {
            show_plinth_callout(
                ui,
                "No deployed cloud LLM instances tracked yet (Idle in scope · 0 calls · 0 tok).",
                false,
                11.5,
                "Click \"+ Register Deployed Cloud LLM\" above when you spin up vLLM / Ollama / SGLang on a cloud GPU to track its actual uptime cost, credit burn on that account, token volume, and hypothetical commercial API price.",
                p,
            );
        } else {
            let usage_map: HashMap<&str, &DeployedInstanceUsage> = cs
                .instances
                .iter()
                .map(|u| (u.instance_id.as_str(), u))
                .collect();
            let mut remove_inst: Option<usize> = None;

            for (idx, inst) in ctrl
                .config
                .cloud_hosting
                .deployed_instances
                .iter_mut()
                .enumerate()
            {
                if idx > 0 {
                    design::divider_h(ui);
                }
                let u = usage_map.get(inst.id.as_str()).copied();
                egui::Frame::new()
                    .fill(Color32::TRANSPARENT)
                    .stroke(Stroke::NONE)
                    .inner_margin(egui::Margin::symmetric(4, 10))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 7.0;
                            if ui.checkbox(&mut inst.enabled, "").changed() {
                                changed = true;
                            }
                            badge(ui, "DEPLOYED CLOUD LLM", p.blue, p);
                            ui.label(design::semibold(&inst.name, 12.5_f32).color(p.text));
                            badge(
                                ui,
                                &format!("{} · {}/hr", inst.gpu_label, fmt_usd_rate(inst.hourly_usd)),
                                p.muted,
                                p,
                            );
                            badge(ui, &format!("Billed to: {}", inst.cloud_account), p.teal, p);

                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if remove_x_btn(ui, "Remove deployed instance", p) {
                                    remove_inst = Some(idx);
                                }
                                if inst.use_manual_hours {
                                    let up_resp = ui.add(
                                        egui::DragValue::new(&mut inst.manual_uptime_hours)
                                            .speed(0.25)
                                            .range(0.0..=100_000.0)
                                            .suffix(" h")
                                            .fixed_decimals(1),
                                    );
                                    if drag_value_committed(ui, &up_resp) {
                                        changed = true;
                                    }
                                }
                                if ui
                                    .selectable_label(inst.use_manual_hours, "Manual hrs")
                                    .clicked()
                                {
                                    inst.use_manual_hours = true;
                                    changed = true;
                                }
                                let auto_h = u.map(|x| x.active_call_hours).unwrap_or(0.0);
                                if ui
                                    .selectable_label(
                                        !inst.use_manual_hours,
                                        format!("Auto ({auto_h:.2}h)"),
                                    )
                                    .clicked()
                                {
                                    inst.use_manual_hours = false;
                                    changed = true;
                                }
                            });
                        });

                        if let Some(u) = u {
                            ui.add_space(8.0);
                            let cache_pct = u
                                .cache_hit_ratio()
                                .map(|ratio| format!("{:.0}% cache", ratio * 100.0))
                                .unwrap_or_else(|| "cache —".to_owned());
                            let tiles = [
                                (
                                    "INSTANCE COST & CREDIT BURN",
                                    fmt_usd(u.instance_cost_usd),
                                    format!(
                                        "{:.2}h × {}/h · Credits {} · Cash {}",
                                        u.billed_hours,
                                        fmt_usd_rate(u.hourly_usd),
                                        fmt_usd(u.covered_by_credits_usd),
                                        fmt_usd(u.net_cash_usd)
                                    ),
                                    p.blue,
                                ),
                                (
                                    "ACTUAL DEPLOYED TOKENS",
                                    format!("{} tok", compact_tokens(u.total_tokens)),
                                    format!(
                                        "{} {} · {} in ({cache_pct}) · {} out",
                                        fmt_int(u.calls),
                                        plural(u.calls, "call", "calls"),
                                        compact_tokens(u.input_tokens),
                                        compact_tokens(u.output_tokens)
                                    ),
                                    p.teal,
                                ),
                                (
                                    "HYPOTHETICAL API PRICE",
                                    fmt_market_equiv_usd(u.hypothetical_api_usd, u.total_tokens, 0),
                                    if u.models_observed.is_empty() {
                                        "No calls matched this deployment yet".to_owned()
                                    } else {
                                        format!(
                                            "Est. API · Models: {}",
                                            u.models_observed.join(", ")
                                        )
                                    },
                                    p.accent,
                                ),
                                (
                                    "EFFECTIVE $/1M & DELTA",
                                    u.effective_usd_per_m_tokens
                                        .map(fmt_usd)
                                        .unwrap_or_else(|| "—".to_owned()),
                                    if u.total_tokens > 0 {
                                        format!(
                                            "{}{} vs commercial API",
                                            if u.savings_vs_api_usd >= 0.0 { "+" } else { "" },
                                            fmt_usd(u.savings_vs_api_usd)
                                        )
                                    } else {
                                        "Awaiting deployed API traffic".to_owned()
                                    },
                                    if u.savings_vs_api_usd >= 0.0 && u.total_tokens > 0 {
                                        p.green
                                    } else {
                                        p.muted
                                    },
                                ),
                            ];
                            show_kpi_grid_4(ui, &tiles, 16.0, p);
                        }
                    });
            }
            if let Some(idx) = remove_inst {
                ctrl.config.cloud_hosting.deployed_instances.remove(idx);
                changed = true;
            }
        }
    });

    changed
}

// ── Pillar 3: Auto-Detected Local Hardware & ACTUAL Local LLM Usage Tracker ──

fn show_econ_local_pillar(
    ui: &mut Ui,
    ctrl: &mut TrackerController,
    r: &TrackerRollup,
    p: theme::Palette,
) -> bool {
    let mut changed = false;
    let hw = ctrl.local_hw.clone();
    let ls = &r.local_summary;

    // Poll vitals strictly until the 2-sample CPU delta is populated or while LLM calls
    // are actively in flight, preserving strict 0.0 Hz idle repaint discipline.
    if ctrl.live_vitals.len() < 2 {
        ui.ctx().request_repaint_after(Duration::from_millis(500));
    } else if r.total.in_flight > 0 {
        ui.ctx().request_repaint_after(Duration::from_secs(2));
    }

    // Section A: Real Hardware Specs Detected on This Exact Machine
    show_section_card(ui, p, Some(p.teal), |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 7.0;
            badge(
                ui,
                if ctrl.local_hw_ready {
                    "THIS MACHINE · AUTO-DETECTED"
                } else {
                    "DETECTING HARDWARE…"
                },
                p.teal,
                p,
            );
            badge(ui, &hw.capability_tier, p.green, p);
            badge(
                ui,
                &hw.accelerator.label(),
                if hw.has_gpu() { p.green } else { p.amber },
                p,
            );
            if let Some(g) = hw.gpus.first() {
                badge(ui, &format!("via {}", g.detection_source), p.muted, p);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ctrl.config.local_hosting.user_customized {
                    if theme::tinted_btn(ui, "Reset to Detected Hardware", p.teal).clicked() {
                        ctrl.config.local_hosting.user_customized = false;
                        ctrl.config.local_hosting.hardware_label = hw.recommended_rig_label.clone();
                        ctrl.config.local_hosting.load_watts = hw.estimated_load_watts;
                        ctrl.config.local_hosting.electricity_usd_per_kwh =
                            hw.electricity_usd_per_kwh;
                        changed = true;
                    }
                } else {
                    badge(ui, "AUTO-APPLIED TO TRACKER", p.green, p);
                }
            });
        });
        ui.add_space(8.0);

        let simd_label = if hw.has_avx512 {
            "AVX-512"
        } else if hw.has_avx2 {
            "AVX2"
        } else if hw.has_neon {
            "NEON"
        } else {
            "scalar"
        };
        let hw_cards = [
            (
                "DETECTED ACCELERATOR",
                if !hw.has_gpu() {
                    hw.accelerator.label()
                } else {
                    format!("{:.0} GB VRAM", hw.total_vram_gb)
                },
                if hw.has_gpu() {
                    format!("{} · {}", hw.accelerator.label(), hw.gpu_headline())
                } else {
                    hw.gpu_headline()
                },
                if !hw.has_gpu() { p.amber } else { p.green },
            ),
            (
                "DETECTED CPU",
                format!(
                    "{}c / {}t · {simd_label}",
                    hw.physical_cores, hw.logical_cores
                ),
                hw.cpu_model.clone(),
                p.teal,
            ),
            (
                "SYSTEM MEMORY",
                format!("{:.1} GB RAM", hw.ram_total_gb),
                format!("{:.1} GB currently available", hw.ram_available_gb),
                p.blue,
            ),
            (
                "EST. LLM POWER DRAW",
                format!("{:.0}W", hw.estimated_load_watts),
                format!(
                    "{}/hr @ ${:.2}/kWh electricity",
                    fmt_usd_rate(hw.estimated_hourly_power_usd),
                    hw.electricity_usd_per_kwh
                ),
                p.accent,
            ),
        ];

        show_kpi_grid_4(ui, &hw_cards, 16.0, p);
        ui.add_space(8.0);
        design::divider_h(ui);
        ui.add_space(6.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(design::caption(
                "RUNNABLE LOCAL MODEL ENVELOPE:",
                p.ink_on(p.teal, p.panel),
            ));
            ui.label(
                RichText::new(&hw.runnable_models_note)
                    .size(11.0)
                    .color(p.text),
            );
        });
        if let Some(hint) = hw
            .gpu_access_hint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            ui.add_space(6.0);
            let hint_fill = p
                .panel
                .lerp_to_gamma(p.amber, if p.dark { 0.16 } else { 0.11 });
            let hint_well = egui::Frame::new()
                .fill(hint_fill)
                .stroke(Stroke::NONE)
                .corner_radius(CornerRadius::same(6))
                .inner_margin(egui::Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        badge(ui, "HOST GPU NOT EXPOSED", p.amber, p);
                        if !hw.unexposed_host_gpus.is_empty() {
                            let names = hw
                                .unexposed_host_gpus
                                .iter()
                                .map(|g| g.name.as_str())
                                .collect::<Vec<_>>()
                                .join(", ");
                            ui.label(design::mono_bold(names, 11.0_f32).color(p.text));
                        }
                    });
                    ui.add_space(3.0);
                    ui.add(egui::Label::new(RichText::new(hint).size(11.0).color(p.text)).wrap());
                });
            let hr = hint_well.response.rect;
            ui.painter().rect_filled(
                Rect::from_min_max(
                    pos2(hr.left() + 1.0, hr.top() + 5.0),
                    pos2(hr.left() + 3.5, hr.bottom() - 5.0),
                ),
                CornerRadius::same(2),
                p.ink_on(p.amber, hint_fill),
            );
        }
    });

    ui.add_space(10.0);

    // SIGNATURE VISUAL #5: Live Hardware Vitals Telemetry Dock (4 synchronized 0.5 Hz sparkline cards)
    show_live_vitals_dock(ui, ctrl, &hw, p);
    ui.add_space(10.0);

    // Section B: STRICTLY ACTUAL Local LLM Usage on This Machine
    show_section_card(ui, p, Some(p.green), |ui| {
        let overall_speed = fmt_tok_s(ls.avg_measured_decode_tok_s, ls.effective_output_tok_s);
        ui.horizontal_wrapped(|ui| {
            ui.label(
                design::semibold("Actual Local LLM Usage", theme::SUBHEADING_TEXT).color(p.text),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                badge(
                    ui,
                    if ls.calls > 0 {
                        "LIVE LOCAL TRAFFIC"
                    } else {
                        "0 LOCAL CALLS YET"
                    },
                    if ls.calls > 0 { p.green } else { p.muted },
                    p,
                );
                if let Some(spd) = &overall_speed {
                    badge(ui, spd, p.teal, p);
                }
            });
        });
        ui.label(
            RichText::new(
                "Tracks strictly calls served by Persona Studio's built-in Local LLM server or external local runtimes (Ollama / vLLM / llama.cpp / models marked Local self-hosted) — never mixes cloud or OAuth tokens into local stats.",
            )
            .size(11.0)
            .color(p.muted),
        );
        ui.add_space(8.0);

        // Compact electricity & actual runtime settings
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(10.0, 5.0);
            ui.label(RichText::new("Load Watts:").size(11.0).color(p.muted));
            let watts_resp = ui.add(
                egui::DragValue::new(&mut ctrl.config.local_hosting.load_watts)
                    .speed(5.0)
                    .range(10.0..=5000.0)
                    .suffix(" W")
                    .fixed_decimals(0),
            );
            if watts_resp.changed() {
                ctrl.config.local_hosting.user_customized = true;
            }
            if drag_value_committed(ui, &watts_resp) {
                ctrl.config.local_hosting.user_customized = true;
                changed = true;
            }
            ui.label(RichText::new("Utility Rate:").size(11.0).color(p.muted));
            let kwh_resp = ui.add(
                egui::DragValue::new(&mut ctrl.config.local_hosting.electricity_usd_per_kwh)
                    .speed(0.01)
                    .range(0.0..=2.0)
                    .prefix("$")
                    .suffix("/kWh")
                    .fixed_decimals(2),
            );
            if kwh_resp.changed() {
                ctrl.config.local_hosting.user_customized = true;
            }
            if drag_value_committed(ui, &kwh_resp) {
                ctrl.config.local_hosting.user_customized = true;
                changed = true;
            }
            ui.label(
                RichText::new(format!(
                    "= {}/hr",
                    fmt_usd_rate(ctrl.config.local_hosting.hourly_power_usd())
                ))
                .monospace()
                .size(11.0)
                .color(p.ink_on(p.teal, p.panel)),
            );
            ui.separator();
            ui.label(RichText::new("Inference Hours:").size(11.0).color(p.muted));
            if ui
                .selectable_label(
                    !ctrl.config.local_hosting.use_manual_hours,
                    format!("Auto ({:.2}h local calls)", ls.active_hours),
                )
                .clicked()
            {
                ctrl.config.local_hosting.use_manual_hours = false;
                changed = true;
            }
            if ui
                .selectable_label(ctrl.config.local_hosting.use_manual_hours, "Manual")
                .clicked()
            {
                ctrl.config.local_hosting.use_manual_hours = true;
                changed = true;
            }
            if ctrl.config.local_hosting.use_manual_hours {
                let hrs_resp = ui.add(
                    egui::DragValue::new(&mut ctrl.config.local_hosting.manual_hours)
                        .speed(0.25)
                        .range(0.0..=100_000.0)
                        .suffix(" h")
                        .fixed_decimals(1),
                );
                if drag_value_committed(ui, &hrs_resp) {
                    changed = true;
                }
            }
        });

        ui.add_space(10.0);

        let cache_pct = ls
            .cache_hit_ratio()
            .map(|r| format!("{:.1}% cache", r * 100.0))
            .unwrap_or_else(|| "cache —".to_owned());
        let speed_sub = overall_speed
            .as_deref()
            .map(|s| format!(" · {s}"))
            .unwrap_or_default();
        let hyp_sub = if ls.net_cache_savings_usd > 0.0001 {
            format!(
                "Commercial API equiv (incl. ~{} net cache savings)",
                fmt_usd(ls.net_cache_savings_usd)
            )
        } else {
            "Commercial API cost of your actual local tokens".to_owned()
        };
        let tiles = [
            (
                "ACTUAL LOCAL TOKENS",
                format!("{} tok", compact_tokens(ls.total_tokens)),
                format!(
                    "{} {} · {} in ({cache_pct}) · {} out{speed_sub}",
                    fmt_int(ls.calls),
                    plural(ls.calls, "call", "calls"),
                    compact_tokens(ls.input_tokens),
                    compact_tokens(ls.output_tokens)
                ),
                if ls.total_tokens > 0 { p.teal } else { p.muted },
            ),
            (
                "ACTUAL ELECTRICITY COST",
                if ls.calls == 0 {
                    "—".to_owned()
                } else {
                    fmt_usd(ls.actual_power_usd)
                },
                if ls.elapsed_ms_total > 0 {
                    format!(
                        "{:.2}h × {}/hr ({:.0}W · {} compute)",
                        ls.billed_hours,
                        fmt_usd_rate(ctrl.config.local_hosting.hourly_power_usd()),
                        ctrl.config.local_hosting.load_watts,
                        fmt_duration_ms(ls.elapsed_ms_total)
                    )
                } else {
                    format!(
                        "{:.2}h × {}/hr ({:.0}W)",
                        ls.billed_hours,
                        fmt_usd_rate(ctrl.config.local_hosting.hourly_power_usd()),
                        ctrl.config.local_hosting.load_watts
                    )
                },
                if ls.actual_power_usd > 0.0 {
                    p.amber
                } else {
                    p.muted
                },
            ),
            (
                "EST. API EQUIV.",
                if ls.calls == 0 {
                    "—".to_owned()
                } else {
                    format!("~{}", fmt_usd(ls.hypothetical_api_usd))
                },
                hyp_sub,
                if ls.hypothetical_api_usd > 0.0 {
                    p.accent
                } else {
                    p.muted
                },
            ),
            (
                "NET LOCAL SAVINGS",
                if ls.total_tokens > 0 {
                    format!(
                        "{}{}",
                        if ls.savings_vs_api_usd >= 0.0 { "+" } else { "" },
                        fmt_usd(ls.savings_vs_api_usd)
                    )
                } else {
                    "—".to_owned()
                },
                ls.effective_usd_per_m_tokens
                    .map(|e| format!("Effective {}/1M tok (electricity)", fmt_usd(e)))
                    .unwrap_or_else(|| "Run a local model to measure".to_owned()),
                if ls.savings_vs_api_usd > 0.0 {
                    p.green
                } else {
                    p.muted
                },
            ),
        ];

        show_kpi_grid_4(ui, &tiles, 16.0, p);

        ui.add_space(10.0);
        if ls.models.is_empty() {
            show_plinth_callout(
                ui,
                "No local LLM calls recorded in this scope yet.",
                true,
                11.5,
                "Use Persona Studio's built-in Local LLM setup or connect an external Ollama, vLLM, or llama.cpp endpoint — or set a model's billing mode to \"Local self-hosted LLM\" in Market Rates — to track live local throughput (tok/s), cache reuse, electricity cost, and hypothetical API savings here.",
                p,
            );
        } else {
            design::divider_h(ui);
            ui.add_space(8.0);
            ui.label(design::caption("LOCAL MODELS SERVED ON THIS MACHINE", p.muted));
            ui.add_space(4.0);
            for (lm_idx, lm) in ls.models.iter().enumerate() {
                if lm_idx > 0 {
                    design::divider_h(ui);
                }
                let lm_speed = fmt_tok_s(lm.avg_measured_decode_tok_s, lm.effective_output_tok_s);
                let lm_cache = lm
                    .cache_hit_ratio()
                    .map(|r| {
                        format!(
                            "{} cached ({:.1}%)",
                            compact_tokens(lm.cached_tokens),
                            r * 100.0
                        )
                    })
                    .unwrap_or_else(|| "cache —".to_owned());
                egui::Frame::new()
                    .fill(Color32::TRANSPARENT)
                    .stroke(Stroke::NONE)
                    .inner_margin(egui::Margin::symmetric(4, 7))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                design::mono_bold(&lm.model, theme::MONO_TEXT).color(p.text),
                            );
                            if let Some(spd) = &lm_speed {
                                badge(ui, spd, p.teal, p);
                            }
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "{} {} · {} tok ({} in / {} out · {lm_cache}) · {} · Hypothetical API ~{}",
                                        fmt_int(lm.calls),
                                        plural(lm.calls, "call", "calls"),
                                        compact_tokens(lm.total_tokens),
                                        compact_tokens(lm.input_tokens),
                                        compact_tokens(lm.output_tokens),
                                        fmt_duration_ms(lm.elapsed_ms_total),
                                        fmt_usd(lm.hypothetical_api_usd)
                                    ))
                                    .monospace()
                                    .size(11.0)
                                    .color(p.ink_on(p.accent, p.panel)),
                                );
                            });
                        });
                    });
            }
        }
    });

    changed
}

// ── SIGNATURE VISUAL #5: Live Hardware Vitals Telemetry Dock (0.5 Hz ONLY while Local Rig is visible) ──

fn show_live_vitals_dock(
    ui: &mut Ui,
    ctrl: &TrackerController,
    hw: &LocalHardwareProfile,
    p: theme::Palette,
) {
    show_instrument_card(ui, p, Some(p.blue), |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                design::semibold("Live Hardware Vitals", theme::SUBHEADING_TEXT).color(p.text),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let sample_n = ctrl.live_vitals.len();
                badge(
                    ui,
                    &format!("0.5 Hz LIVE · {sample_n}/60 SAMPLES"),
                    if sample_n > 0 { p.teal } else { p.muted },
                    p,
                );
            });
        });
        ui.add_space(7.0);

        let latest = ctrl.live_vitals.back();

        // 1. CPU % series
        let cpu_series: Vec<f64> = ctrl
            .live_vitals
            .iter()
            .filter_map(|s| s.cpu_percent.map(|v| f64::from(v.clamp(0.0, 100.0))))
            .collect();
        let cpu_cur = latest.and_then(|s| s.cpu_percent);
        let cpu_val = cpu_cur
            .map(|v| format!("{v:.1}%"))
            .unwrap_or_else(|| "Sampling…".to_owned());
        let cpu_sub = format!("{}c / {}t host CPU", hw.physical_cores, hw.logical_cores);

        // 2. Live RAM series
        let ram_total = latest
            .map(|s| s.ram_total_gb)
            .filter(|v| *v > 0.0)
            .unwrap_or(hw.ram_total_gb as f32)
            .max(0.1);
        let ram_series: Vec<f64> = ctrl
            .live_vitals
            .iter()
            .map(|s| f64::from(s.ram_used_gb.max(0.0)))
            .collect();
        let (ram_val, ram_sub) = if let Some(s) = latest {
            let pct = ((s.ram_used_gb / ram_total) * 100.0).clamp(0.0, 100.0);
            (
                format!("{:.1} / {:.1} GB", s.ram_used_gb, ram_total),
                format!("{:.1} GB free ({pct:.0}% used)", s.ram_available_gb),
            )
        } else {
            (
                format!("— / {:.1} GB", ram_total),
                format!("{:.1} GB detected available", hw.ram_available_gb),
            )
        };

        // 3. GPU % & VRAM headroom
        let gpu_series: Vec<f64> = ctrl
            .live_vitals
            .iter()
            .filter_map(|s| {
                s.gpu_percent
                    .map(|v| f64::from(v.clamp(0.0, 100.0)))
                    .or_else(|| {
                        let used = s.vram_used_gb?;
                        let tot = s.vram_total_gb.filter(|t| *t > 0.0)?;
                        Some(f64::from(((used / tot) * 100.0).clamp(0.0, 100.0)))
                    })
            })
            .collect();
        let gpu_cur = latest.and_then(|s| s.gpu_percent);
        let vram_used = latest.and_then(|s| s.vram_used_gb);
        let vram_total = latest
            .and_then(|s| s.vram_total_gb)
            .filter(|t| *t > 0.0)
            .or_else(|| {
                (hw.has_gpu() && hw.total_vram_gb > 0.0).then_some(hw.total_vram_gb as f32)
            });
        let (gpu_val, gpu_sub, gpu_tone) = if let Some(gp) = gpu_cur {
            let vram_note = match (vram_used, vram_total) {
                (Some(u), Some(t)) => {
                    format!("VRAM {u:.1}/{t:.1} GB ({:.1} GB free)", (t - u).max(0.0))
                }
                (None, Some(t)) => format!("{t:.0} GB VRAM total"),
                _ => hw.accelerator.label(),
            };
            (format!("{gp:.0}% GPU"), vram_note, p.green)
        } else if let (Some(u), Some(t)) = (vram_used, vram_total) {
            (
                format!("{u:.1} / {t:.1} GB"),
                format!("VRAM headroom: {:.1} GB free", (t - u).max(0.0)),
                p.green,
            )
        } else if hw.has_gpu() {
            (
                format!("{:.0} GB VRAM", hw.total_vram_gb),
                format!("{} · telemetry unavailable", hw.accelerator.label()),
                p.teal,
            )
        } else {
            (
                "CPU-only".to_owned(),
                "No exposed GPU sensor on this host".to_owned(),
                p.muted,
            )
        };

        // 4. Live Power Watts & Thermals
        let power_series: Vec<f64> = ctrl
            .live_vitals
            .iter()
            .filter_map(|s| s.power_watts.map(|v| f64::from(v.max(0.0))))
            .collect();
        let power_cur = latest.and_then(|s| s.power_watts);
        let temp_cur = latest.and_then(|s| s.temp_celsius);
        let temp_str = temp_cur.map(|c| format!(" · {c:.0}°C")).unwrap_or_default();
        let hot = temp_cur.is_some_and(|c| c >= 82.0);
        let (pwr_val, pwr_sub, pwr_tone) = if let Some(w) = power_cur {
            let hourly =
                (f64::from(w) / 1000.0) * ctrl.config.local_hosting.electricity_usd_per_kwh;
            (
                format!("{w:.1} W"),
                format!("Live draw ({}/hr){temp_str}", fmt_usd_rate(hourly)),
                if hot { p.coral } else { p.amber },
            )
        } else {
            (
                format!("{:.0} W est.", ctrl.config.local_hosting.load_watts),
                format!(
                    "No power sensor · {}/hr{temp_str}",
                    fmt_usd_rate(ctrl.config.local_hosting.hourly_power_usd())
                ),
                if hot { p.coral } else { p.muted },
            )
        };

        struct VitalCard<'a> {
            title: &'a str,
            value: String,
            sub: String,
            tone: Color32,
            series: Vec<f64>,
            fixed_max: Option<f64>,
            unit: &'a str,
        }

        let gpu_has_sensor = !gpu_series.is_empty()
            || gpu_cur.is_some()
            || vram_used.is_some()
            || (ctrl.live_vitals.is_empty() && hw.has_gpu());
        let pwr_has_sensor =
            !power_series.is_empty() || power_cur.is_some() || ctrl.live_vitals.is_empty();

        let mut active_cards: Vec<VitalCard<'_>> = Vec::with_capacity(4);
        let mut collapsed_sensors: Vec<(&str, String, String, Color32)> = Vec::new();

        active_cards.push(VitalCard {
            title: "CPU UTILIZATION",
            value: cpu_val,
            sub: cpu_sub,
            tone: p.teal,
            series: cpu_series,
            fixed_max: Some(100.0),
            unit: "%",
        });
        active_cards.push(VitalCard {
            title: "LIVE SYSTEM RAM",
            value: ram_val,
            sub: ram_sub,
            tone: p.blue,
            series: ram_series,
            fixed_max: Some(f64::from(ram_total)),
            unit: " GB",
        });
        if gpu_has_sensor {
            active_cards.push(VitalCard {
                title: "GPU & VRAM HEADROOM",
                value: gpu_val,
                sub: gpu_sub,
                tone: gpu_tone,
                series: gpu_series,
                fixed_max: Some(100.0),
                unit: "%",
            });
        } else {
            collapsed_sensors.push(("GPU & VRAM", gpu_val, gpu_sub, gpu_tone));
        }
        if pwr_has_sensor {
            active_cards.push(VitalCard {
                title: "POWER & THERMALS",
                value: pwr_val,
                sub: pwr_sub,
                tone: pwr_tone,
                series: power_series,
                fixed_max: None,
                unit: " W",
            });
        } else {
            collapsed_sensors.push(("POWER & THERMALS", pwr_val, pwr_sub, pwr_tone));
        }

        let render_vital = |col: &mut Ui, idx: usize| {
            let c = &active_cards[idx];
            col.vertical(|ui| {
                ui.set_width(ui.available_width());
                ui.label(design::caption(c.title, p.muted));
                ui.label(design::mono_bold(&c.value, 16.0_f32).color(p.ink_on(c.tone, p.panel)));
                ui.add_space(4.0);
                let sw = ui.available_width().max(64.0);
                let (srect, sresp) = ui.allocate_exact_size(vec2(sw, 30.0), Sense::hover());
                paint_sparkline(
                    ui.painter(),
                    srect,
                    &c.series,
                    SparklineSpec::vital(c.tone, c.fixed_max),
                    p,
                );
                if !c.series.is_empty() {
                    sresp.on_hover_ui(|ui| {
                        let min_v = c.series.iter().copied().fold(f64::INFINITY, f64::min);
                        let max_v = c.series.iter().copied().fold(0.0_f64, f64::max);
                        let avg_v = c.series.iter().sum::<f64>() / c.series.len() as f64;
                        ui.label(format!(
                            "{} ({} {})\nMin: {:.1}{} · Avg: {:.1}{} · Max: {:.1}{}",
                            c.title,
                            c.series.len(),
                            plural(c.series.len() as u64, "sample", "samples"),
                            min_v,
                            c.unit,
                            avg_v,
                            c.unit,
                            max_v,
                            c.unit,
                        ));
                    });
                }
                ui.add_space(3.0);
                ui.add(
                    egui::Label::new(RichText::new(&c.sub).size(11.0).color(p.muted)).truncate(),
                );
            });
        };

        let avail = ui.available_width();
        let max_cols = if avail >= 860.0 {
            4
        } else if avail >= 480.0 {
            2
        } else {
            1
        };
        let cols = active_cards.len().clamp(1, max_cols);
        if cols == 1 {
            for idx in 0..active_cards.len() {
                if idx > 0 {
                    ui.add_space(6.0);
                }
                render_vital(ui, idx);
            }
        } else if active_cards.len() <= cols {
            ui.columns(active_cards.len(), |columns| {
                for (c, col) in columns.iter_mut().enumerate() {
                    render_vital(col, c);
                }
            });
        } else {
            responsive_grid_4(ui, active_cards.len(), render_vital);
        }

        if !collapsed_sensors.is_empty() {
            ui.add_space(8.0);
            design::divider_h(ui);
            ui.add_space(5.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(10.0, 4.0);
                for (idx, (title, val, sub, tone)) in collapsed_sensors.iter().enumerate() {
                    if idx > 0 {
                        ui.label(
                            RichText::new("·")
                                .size(11.0)
                                .color(p.muted_subtle()),
                        );
                    }
                    ui.label(design::caption(title, p.muted));
                    ui.label(
                        design::mono_bold(val, 11.0_f32).color(p.ink_on(*tone, p.panel)),
                    );
                    ui.label(RichText::new(format!("({sub})")).size(11.0).color(p.muted));
                }
            });
        }
    });
}

// ── Pillar 4: Market Rates & Per-Model Billing Overrides (Clean Tabular Ledger) ──

fn show_econ_rates_pillar(
    ui: &mut Ui,
    ctrl: &mut TrackerController,
    r: &TrackerRollup,
    p: theme::Palette,
) -> bool {
    let mut changed = false;
    show_section_card(ui, p, Some(p.accent), |ui| {
        ui.label(
            design::semibold("Market Rates & Billing Overrides", theme::SUBHEADING_TEXT)
                .color(p.text),
        );
        ui.label(
            RichText::new(
                "When actual spend is $0 (Free API, OAuth Subscription, Local LLM, Cloud GPU, or Google Colab Compute Units), these per-1M-token rates calculate the commercial API equivalent value. Live OpenRouter catalog rates apply automatically.",
            )
            .size(11.0)
            .color(p.muted),
        );
        ui.add_space(8.0);

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(
                RichText::new("Fallback benchmark (unknown models):")
                    .size(11.0)
                    .color(p.muted),
            );
            for &(label, inp, cac, out) in BENCHMARK_RATE_PRESETS {
                let active = (ctrl.config.default_fallback_rate.input_per_m - inp).abs() < 0.001
                    && (ctrl.config.default_fallback_rate.output_per_m - out).abs() < 0.001;
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(format!("{label} (${inp:.2} in / ${out:.2} out)"))
                                .size(11.0)
                                .color(if active { p.text } else { p.muted }),
                        )
                        .fill(if active { p.selection } else { p.field })
                        .stroke(Stroke::new(
                            if active { 1.0_f32 } else { 0.75_f32 },
                            if active { p.accent } else { p.border },
                        ))
                        .corner_radius(CornerRadius::same(6)),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    ctrl.config.default_fallback_rate = RateCard {
                        input_per_m: inp,
                        cached_read_per_m: cac,
                        cache_write_per_m: inp,
                        cache_write_1h_per_m: None,
                        output_per_m: out,
                        label: label.to_owned(),
                    };
                    changed = true;
                }
            }
        });
        ui.add_space(8.0);

        if let Some(editing) = ctrl.editing_model.clone() {
            egui::Frame::new()
                .fill(p.field)
                .stroke(Stroke::new(1.0_f32, p.accent))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            design::semibold(
                                format!("Custom Rate for {editing} (USD per 1M tokens):"),
                                12.0_f32,
                            )
                            .color(p.text),
                        );
                        for (lbl, buf) in [
                            ("Input $:", &mut ctrl.edit_in_str),
                            ("Cached $:", &mut ctrl.edit_cached_str),
                            ("Write $:", &mut ctrl.edit_write_str),
                            ("Output $:", &mut ctrl.edit_out_str),
                        ] {
                            ui.label(RichText::new(lbl).size(12.0).color(p.muted));
                            ui.add(egui::TextEdit::singleline(buf).desired_width(58.0));
                        }
                        if theme::primary_btn(ui, "Save rate").clicked() {
                            let inp = ctrl.edit_in_str.trim().parse::<f64>().unwrap_or(0.5);
                            let cac = ctrl
                                .edit_cached_str
                                .trim()
                                .parse::<f64>()
                                .unwrap_or(inp * 0.25);
                            let wrt = ctrl.edit_write_str.trim().parse::<f64>().unwrap_or(inp);
                            let out = ctrl.edit_out_str.trim().parse::<f64>().unwrap_or(2.0);
                            ctrl.config.custom_model_rates.insert(
                                editing.clone(),
                                RateCard {
                                    input_per_m: inp.max(0.0),
                                    cached_read_per_m: cac.max(0.0),
                                    cache_write_per_m: wrt.max(0.0),
                                    cache_write_1h_per_m: ctrl.edit_write_1h,
                                    output_per_m: out.max(0.0),
                                    label: "User custom".to_owned(),
                                },
                            );
                            ctrl.editing_model = None;
                            changed = true;
                        }
                        if ctrl.config.custom_model_rates.contains_key(&editing)
                            && theme::ghost_btn(ui, "Reset to Auto").clicked()
                        {
                            ctrl.config.custom_model_rates.remove(&editing);
                            ctrl.editing_model = None;
                            changed = true;
                        }
                        if theme::ghost_btn(ui, "Cancel").clicked() {
                            ctrl.editing_model = None;
                        }
                    });
                });
            ui.add_space(8.0);
        }

        if r.models.len() > 3 {
            let mw = ui.available_width().clamp(180.0, 260.0);
            ui.allocate_ui_with_layout(
                vec2(mw, ui.spacing().interact_size.y),
                Layout::left_to_right(Align::Center),
                |ui| {
                    ui.set_width(mw);
                    design::search_field(
                        ui,
                        &mut ctrl.model_search,
                        "Filter observed models…",
                        "llm-tracker-model-search",
                    );
                },
            );
            ui.add_space(6.0);
        }
        let mq = ctrl.model_search.trim().to_ascii_lowercase();

        // Horizontal scroll guarantees zero clipping on narrow viewports!
        egui::ScrollArea::horizontal()
            .id_salt("llm-tracker-rates-scroll")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                egui::Grid::new("market-rates-table")
                    .num_columns(5)
                    .spacing(vec2(14.0, 6.0))
                    .striped(true)
                    .show(ui, |ui| {
                        for hdr in [
                            "MODEL & PROVIDER",
                            "BILLING MODE",
                            "IN / CACHE READ / WRITE / OUT (PER 1M)",
                            "RATE SOURCE",
                            "",
                        ] {
                            ui.label(design::caption(hdr, p.muted));
                        }
                        ui.end_row();

                        for m in &r.models {
                            if !mq.is_empty()
                                && !m.model.to_ascii_lowercase().contains(&mq)
                                && !m.provider_label.to_ascii_lowercase().contains(&mq)
                            {
                                continue;
                            }
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                ui.label(
                                    design::mono_bold(&m.model, theme::MONO_TEXT).color(p.text),
                                )
                                .on_hover_text(&m.model);
                                ui.label(
                                    RichText::new(format!("({})", m.provider_label))
                                        .size(11.0)
                                        .color(p.muted),
                                );
                            });
                            let cur_override =
                                ctrl.config.billing_override(&m.provider_label, &m.model);
                            let combo_label = match cur_override {
                                Some(bm) => bm.label().to_owned(),
                                None => format!("Auto ({})", m.billing_mode.short_badge()),
                            };
                            egui::ComboBox::from_id_salt((
                                "billing-override",
                                &m.model,
                                &m.provider_label,
                            ))
                            .selected_text(RichText::new(combo_label).size(11.0))
                            .width(160.0)
                            .show_ui(ui, |ui| {
                                if ui
                                    .selectable_label(cur_override.is_none(), "Auto-detect")
                                    .clicked()
                                {
                                    ctrl.config
                                        .clear_billing_override(&m.provider_label, &m.model);
                                    changed = true;
                                }
                                for bm in BillingMode::ALL {
                                    if ui
                                        .selectable_label(cur_override == Some(bm), bm.label())
                                        .clicked()
                                    {
                                        ctrl.config.set_billing_override(
                                            &m.provider_label,
                                            &m.model,
                                            bm,
                                        );
                                        changed = true;
                                    }
                                }
                            });
                            ui.label(
                                RichText::new(format!(
                                    "${:.2} in · ${:.2} read · ${:.2} write · ${:.2} out",
                                    m.rate.input_per_m,
                                    m.rate.cached_read_per_m,
                                    m.rate.cache_write_per_m,
                                    m.rate.output_per_m,
                                ))
                                .monospace()
                                .size(11.0)
                                .color(p.text),
                            );
                            badge(ui, m.rate_source.label(), p.muted, p).on_hover_ui(|ui| {
                                ui.label(format!("Matched pricing entry: {}", m.matched_id));
                            });
                            if theme::ghost_btn(ui, "Edit rate").clicked() {
                                begin_edit_model_rate(ctrl, m);
                            }
                            ui.end_row();
                        }
                    });
            });
    });
    changed
}
