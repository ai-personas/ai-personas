//! Tab 3: Breakdown (Tasks, Models, Personas, Workspaces, Providers).

use super::{
    economics::begin_edit_model_rate,
    fmt::{
        badge, billing_color, clip_str, fmt_cache_pct, fmt_market_equiv_usd,
        fmt_raw_bytes_compact, fmt_row_billed, fmt_tokens_with_unknown, format_call_subcounts,
        frameless_link, is_colab_disconnect_call, mini_metric_bar, paint_inline_persona_sigil,
        persona_key, plural, show_section_card,
    },
    fmt_int, fmt_usd,
};
use super::super::{
    pricing::BillingMode,
    store::{fmt_span, fmt_utc_datetime, CallRecord, MetricBucket, TrackerRollup, TrackerScope},
    BreakdownKind, CallFilter, EconomicsSubTab, TrackerAction, TrackerController, TrackerTab,
};
use crate::desktop::{design, theme};
use eframe::egui::{self, Align, Color32, CornerRadius, Layout, RichText, Sense, Stroke, Ui};
use std::{collections::HashMap, hash::Hash};

fn fmt_net_cache_savings(m: &MetricBucket) -> String {
    if (m.unreported_token_calls > 0 || m.unreported_cost_calls > 0)
        && m.cache_reported_calls == 0
    {
        "unknown".to_owned()
    } else if m.cache_reported_calls == 0 {
        "—".to_owned()
    } else if m.unreported_token_calls > 0 {
        format!(
            "{} (+{} unknown)",
            fmt_usd(m.net_cache_savings_usd),
            m.unreported_token_calls,
        )
    } else {
        fmt_usd(m.net_cache_savings_usd)
    }
}

#[derive(Default, Clone, Copy)]
struct LatestDisconnect {
    latest_is_colab_dc: bool,
    seen_latest: bool,
}

impl LatestDisconnect {
    fn observe(&mut self, c: &CallRecord) {
        if !self.seen_latest {
            self.seen_latest = true;
            self.latest_is_colab_dc = matches!(c.state.as_str(), "provider_failed" | "failed")
                && is_colab_disconnect_call(c);
        }
    }

    fn is_disconnect_block(self, m: &MetricBucket) -> bool {
        self.latest_is_colab_dc
            || (m.colab_disconnects > 0 && m.rate_limited_429 == 0 && m.quota_hits == 0)
    }
}

/// Clickable recessed sub-card ledger row with zero-lag same-frame hover highlight.
pub(super) fn hover_row(
    ui: &mut Ui,
    id_salt: impl Hash,
    margin_y: i8,
    alert_border: bool,
    hover_text: &str,
    p: theme::Palette,
    add_contents: impl FnOnce(&mut Ui),
) -> egui::Response {
    let bg_slot = ui.painter().add(egui::Shape::Noop);
    let inner = egui::Frame::new()
        .fill(Color32::TRANSPARENT)
        .stroke(Stroke::NONE)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(10, margin_y))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui);
        });
    let rect = inner.response.rect;
    let row_resp = ui
        .interact(rect, ui.id().with(id_salt), Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(hover_text);
    let hov_now = row_resp.hovered() || row_resp.has_focus();
    let row_bg = if hov_now {
        p.field.lerp_to_gamma(p.hover, 0.72)
    } else {
        p.field
    };
    let row_stroke = if alert_border {
        Stroke::new(0.85_f32, p.coral)
    } else if hov_now {
        Stroke::new(0.75_f32, p.border)
    } else {
        Stroke::new(0.75_f32, p.hairline)
    };
    let cr = CornerRadius::same(6);
    ui.painter().set(
        bg_slot,
        egui::Shape::Vec(vec![
            egui::epaint::RectShape::filled(rect, cr, row_bg).into(),
            egui::epaint::RectShape::stroke(rect, cr, row_stroke, egui::StrokeKind::Inside).into(),
        ]),
    );
    row_resp
}

fn plain_row(
    ui: &mut Ui,
    alert_border: bool,
    p: theme::Palette,
    add_contents: impl FnOnce(&mut Ui),
) {
    let row_stroke = if alert_border {
        Stroke::new(0.85_f32, p.coral)
    } else {
        Stroke::new(0.75_f32, p.hairline)
    };
    egui::Frame::new()
        .fill(p.field)
        .stroke(row_stroke)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(10, 7))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add_contents(ui);
        });
}

struct BreakdownSection<'a> {
    accent: Option<Color32>,
    title: &'a str,
    subtitle: Option<&'a str>,
}

fn show_breakdown_section_card<T>(
    ui: &mut Ui,
    p: theme::Palette,
    section: BreakdownSection<'_>,
    items: &[T],
    metrics_of: impl Fn(&T) -> &MetricBucket,
    mut render_row: impl FnMut(&mut Ui, usize, &T, u64),
) {
    show_section_card(ui, p, section.accent, |ui| {
        if let Some(sub) = section.subtitle {
            ui.horizontal_wrapped(|ui| {
                ui.label(design::semibold(section.title, 15.0_f32).color(p.text));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new(sub).size(11.0).color(p.muted));
                });
            });
        } else {
            ui.label(design::semibold(section.title, 15.0_f32).color(p.text));
        }
        ui.add_space(6.0);
        let max_tok = items
            .iter()
            .map(|item| metrics_of(item).total_tokens)
            .max()
            .unwrap_or(1)
            .max(1);
        for (idx, item) in items.iter().enumerate() {
            if idx > 0 {
                ui.add_space(5.0);
            }
            render_row(ui, idx, item, max_tok);
        }
    });
}

struct RowSummary<'a> {
    metrics: &'a MetricBucket,
    max_tok: u64,
    stat: String,
    caption: String,
}

fn show_breakdown_row(
    ui: &mut Ui,
    row: &RowSummary<'_>,
    p: theme::Palette,
    left: impl FnOnce(&mut Ui),
    right_actions: impl FnOnce(&mut Ui),
) {
    if ui.available_width() >= 720.0 {
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                right_actions(ui);
                ui.label(
                    RichText::new(&row.stat)
                        .monospace()
                        .size(11.0)
                        .color(p.ink_on(p.accent, p.field)),
                );
                ui.add_space(8.0);
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    left(ui);
                });
            });
        });
    } else {
        ui.horizontal_wrapped(|ui| {
            left(ui);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                right_actions(ui);
                ui.label(
                    RichText::new(&row.stat)
                        .monospace()
                        .size(11.0)
                        .color(p.ink_on(p.accent, p.field)),
                );
            });
        });
    }
    ui.add_space(4.0);
    mini_metric_bar(
        ui,
        row.metrics.total_tokens,
        row.max_tok,
        row.metrics.cache_hit_ratio(),
        &row.caption,
        p,
    );
}

pub(super) fn show_breakdown_tab(
    ui: &mut Ui,
    ctrl: &mut TrackerController,
    r: &TrackerRollup,
    p: theme::Palette,
    actions: &mut Vec<TrackerAction>,
) {
    let sub_tabs = [
        (BreakdownKind::Tasks, "Tasks", Some(r.tasks.len())),
        (BreakdownKind::Models, "Models & Rates", Some(r.models.len())),
        (BreakdownKind::Personas, "Personas", Some(r.personas.len())),
        (BreakdownKind::Workspaces, "Workspaces", Some(r.workspaces.len())),
        (BreakdownKind::Providers, "Providers", Some(r.providers.len())),
    ];
    design::segmented_tabs(
        ui,
        "llm-tracker-breakdown-tabs",
        &mut ctrl.breakdown,
        &sub_tabs,
        Some(p.teal),
    );
    ui.add_space(8.0);

    match ctrl.breakdown {
        BreakdownKind::Tasks => {
            let single_workspace = !matches!(r.scope, TrackerScope::Global);
            let mut task_dc: HashMap<(&std::path::Path, &str), LatestDisconnect> = HashMap::new();
            for ec in &r.recent_calls {
                task_dc
                    .entry((ec.raw.workspace_dir.as_path(), ec.raw.work_id.as_str()))
                    .or_default()
                    .observe(&ec.raw);
            }
            show_breakdown_section_card(
                ui,
                p,
                BreakdownSection {
                    accent: Some(p.teal),
                    title: "Per-Task Token Volume & Dates",
                    subtitle: Some("Click any task to scope Observatory"),
                },
                &r.tasks,
                |t| &t.metrics,
                |ui, t_idx, task, max_tok| {
                    let dc = task_dc
                        .get(&(task.workspace_dir.as_path(), task.work_id.as_str()))
                        .copied()
                        .unwrap_or_default()
                        .is_disconnect_block(&task.metrics);
                    let is_true_quota_block = task.quota_blocked_now && !dc;
                    let is_dc_block = task.quota_blocked_now && dc;
                    let calls_detail = if task.metrics.abandoned > 0
                        || task.metrics.uncertain_calls > 0
                        || task.metrics.rehearsals > 0
                        || task.metrics.provider_failed > 0
                        || task.metrics.rejected > 0
                        || task.metrics.in_flight > 0
                    {
                        format!(
                            "{} {} ({})",
                            fmt_int(task.metrics.calls),
                            plural(task.metrics.calls, "call", "calls"),
                            format_call_subcounts(&task.metrics, true),
                        )
                    } else {
                        format!(
                            "{} {}",
                            fmt_int(task.metrics.calls),
                            plural(task.metrics.calls, "call", "calls")
                        )
                    };
                    let acct_part = if task.accounts_used.is_empty() {
                        String::new()
                    } else {
                        format!(" · {}", task.accounts_used.join(", "))
                    };
                    let studio_part = if single_workspace {
                        String::new()
                    } else {
                        format!(" · {}", task.workspace_name)
                    };
                    let bytes_part = fmt_raw_bytes_compact(&task.metrics)
                        .map(|b| format!(" · {b}"))
                        .unwrap_or_default();
                    let row = RowSummary {
                        metrics: &task.metrics,
                        max_tok,
                        stat: if task.metrics.calls == 0 {
                            "Idle in scope · 0 calls".to_owned()
                        } else {
                            format!(
                                "{} | Est. API equiv. {}",
                                fmt_row_billed(&task.metrics, None, "Est."),
                                fmt_market_equiv_usd(
                                    task.metrics.market_equiv_usd,
                                    task.metrics.total_tokens,
                                    task.metrics.unreported_token_calls,
                                ),
                            )
                        },
                        caption: format!(
                            "{}{acct_part}{studio_part} · {calls_detail} · {} tok · {} cache{bytes_part}",
                            fmt_span(task.first_call_unix, task.last_call_unix),
                            fmt_tokens_with_unknown(
                                task.metrics.total_tokens,
                                task.metrics.unreported_token_calls,
                            ),
                            fmt_cache_pct(task.metrics.cache_hit_ratio()),
                        ),
                    };
                    let resp = hover_row(
                        ui,
                        ("bd-task-hov", t_idx, &task.workspace_dir, &task.work_id),
                        7,
                        is_true_quota_block,
                        "Click to scope tracker to this task",
                        p,
                        |ui| {
                            show_breakdown_row(
                                ui,
                                &row,
                                p,
                                |ui| {
                                    let (st, tone) =
                                        if task.open { ("OPEN", p.teal) } else { ("DONE", p.muted) };
                                    badge(ui, st, tone, p);
                                    if is_true_quota_block {
                                        badge(ui, "429 QUOTA", p.coral, p);
                                    } else if is_dc_block {
                                        badge(ui, "502 DISCONNECT", p.amber, p);
                                    }
                                    if task.delegated_tasks > 0 {
                                        let wc_lbl = if task.delegated_tasks_active > 0 {
                                            format!(
                                                "{} {} ({} active)",
                                                task.delegated_tasks,
                                                plural(task.delegated_tasks, "workcell", "workcells"),
                                                task.delegated_tasks_active,
                                            )
                                        } else {
                                            format!(
                                                "{} {}",
                                                task.delegated_tasks,
                                                plural(task.delegated_tasks, "workcell", "workcells"),
                                            )
                                        };
                                        badge(
                                            ui,
                                            &wc_lbl,
                                            if task.delegated_tasks_active > 0 {
                                                p.teal
                                            } else {
                                                p.muted
                                            },
                                            p,
                                        );
                                    }
                                    ui.add(
                                        egui::Label::new(
                                            design::semibold(&task.work_title, 12.5).color(p.text),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(&task.work_title);
                                },
                                |_| {},
                            );
                        },
                    );
                    if resp.clicked() {
                        ctrl.scope = TrackerScope::Task {
                            workspace: task.workspace_dir.clone(),
                            work_id: task.work_id.clone(),
                        };
                        ctrl.tab = TrackerTab::Overview;
                        ctrl.recompute();
                    }
                },
            );
        }

        BreakdownKind::Models => {
            show_breakdown_section_card(
                ui,
                p,
                BreakdownSection {
                    accent: Some(p.accent),
                    title: "Models, Billing Modes & Resolved Market Rates",
                    subtitle: None,
                },
                &r.models,
                |m| &m.metrics,
                |ui, _, m, max_tok| {
                    let calls_detail = if m.metrics.abandoned > 0
                        || m.metrics.uncertain_calls > 0
                        || m.metrics.rehearsals > 0
                        || m.metrics.provider_failed > 0
                        || m.metrics.rejected > 0
                        || m.metrics.in_flight > 0
                    {
                        format!(
                            "{} {} ({})",
                            m.metrics.calls,
                            plural(m.metrics.calls, "call", "calls"),
                            format_call_subcounts(&m.metrics, true),
                        )
                    } else {
                        format!(
                            "{} {}",
                            m.metrics.calls,
                            plural(m.metrics.calls, "call", "calls")
                        )
                    };
                    let bytes_part = fmt_raw_bytes_compact(&m.metrics)
                        .map(|b| format!(" · {b}"))
                        .unwrap_or_default();
                    let row = RowSummary {
                        metrics: &m.metrics,
                        max_tok,
                        stat: if m.metrics.calls == 0 {
                            "Idle in scope · 0 calls".to_owned()
                        } else {
                            format!(
                                "{} | Est. API equiv. {} (net cache {})",
                                fmt_row_billed(&m.metrics, Some(m.billing_mode), "Est."),
                                fmt_market_equiv_usd(
                                    m.metrics.market_equiv_usd,
                                    m.metrics.total_tokens,
                                    m.metrics.unreported_token_calls,
                                ),
                                fmt_net_cache_savings(&m.metrics),
                            )
                        },
                        caption: format!(
                            "{} · {} · {calls_detail} · {} tok · Rate: ${:.2} in / ${:.2} cache / ${:.2} write / ${:.2} out per 1M{bytes_part}",
                            fmt_span(m.first_unix, m.last_unix),
                            m.provider_label,
                            fmt_tokens_with_unknown(
                                m.metrics.total_tokens,
                                m.metrics.unreported_token_calls,
                            ),
                            m.rate.input_per_m,
                            m.rate.cached_read_per_m,
                            m.rate.cache_write_per_m,
                            m.rate.output_per_m,
                        ),
                    };
                    plain_row(ui, false, p, |ui| {
                        show_breakdown_row(
                            ui,
                            &row,
                            p,
                            |ui| {
                                badge(
                                    ui,
                                    m.billing_mode.short_badge(),
                                    billing_color(m.billing_mode, p),
                                    p,
                                );
                                ui.label(design::mono_bold(&m.model, 12.0).color(p.text));
                                badge(ui, m.rate_source.label(), p.muted, p).on_hover_ui(|ui| {
                                    ui.label(format!(
                                        "Resolved market rate via {} → {}",
                                        m.rate_source.label(),
                                        m.matched_id
                                    ));
                                });
                            },
                            |ui| {
                                if frameless_link(ui, "Edit rate / mode", p.accent, p) {
                                    begin_edit_model_rate(ctrl, m);
                                    ctrl.tab = TrackerTab::Economics;
                                    ctrl.econ_tab = EconomicsSubTab::MarketRates;
                                }
                            },
                        );
                    });
                },
            );
        }

        BreakdownKind::Personas => {
            let single_workspace = !matches!(r.scope, TrackerScope::Global);
            show_breakdown_section_card(
                ui,
                p,
                BreakdownSection {
                    accent: Some(p.purple),
                    title: "Per-Persona Token & Cache Breakdown",
                    subtitle: Some("Click any persona to filter Calls"),
                },
                &r.personas,
                |a| &a.metrics,
                |ui, p_idx, per, max_tok| {
                    let pid = persona_key(&per.actor, &per.actor_label);
                    let subcounts = format_call_subcounts(&per.metrics, true);
                    let studio_part = if single_workspace {
                        String::new()
                    } else {
                        format!(" · {}", per.workspace_name)
                    };
                    let bytes_part = fmt_raw_bytes_compact(&per.metrics)
                        .map(|b| format!(" · {b}"))
                        .unwrap_or_default();
                    let row = RowSummary {
                        metrics: &per.metrics,
                        max_tok,
                        stat: format!(
                            "Est. API equiv. {} · {} tok",
                            fmt_market_equiv_usd(
                                per.metrics.market_equiv_usd,
                                per.metrics.total_tokens,
                                per.metrics.unreported_token_calls,
                            ),
                            fmt_tokens_with_unknown(
                                per.metrics.total_tokens,
                                per.metrics.unreported_token_calls,
                            ),
                        ),
                        caption: format!(
                            "{}{studio_part} · {} {} ({subcounts}) · {} cache{bytes_part}",
                            fmt_span(per.first_unix, per.last_unix),
                            fmt_int(per.metrics.calls),
                            plural(per.metrics.calls, "call", "calls"),
                            fmt_cache_pct(per.metrics.cache_hit_ratio()),
                        ),
                    };
                    let resp = hover_row(
                        ui,
                        ("bd-per-hov", p_idx, pid),
                        7,
                        false,
                        "Click to filter Calls tab to this persona",
                        p,
                        |ui| {
                            show_breakdown_row(
                                ui,
                                &row,
                                p,
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 7.0;
                                    let sigil_col = paint_inline_persona_sigil(
                                        ui,
                                        pid,
                                        &per.actor_label,
                                        20.0,
                                    );
                                    ui.label(
                                        design::semibold(&per.actor_label, 12.5)
                                            .color(p.ink_on(sigil_col, p.field)),
                                    );
                                    badge(ui, &per.primary_model, p.teal, p);
                                    badge(ui, &per.account_display, p.muted, p);
                                    if per.metrics.rate_limited_429 > 0 {
                                        badge(
                                            ui,
                                            &format!("{} × 429", per.metrics.rate_limited_429),
                                            p.coral,
                                            p,
                                        );
                                    }
                                    if per.metrics.colab_disconnects > 0 {
                                        badge(
                                            ui,
                                            &format!(
                                                "{} {}",
                                                per.metrics.colab_disconnects,
                                                plural(
                                                    per.metrics.colab_disconnects,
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
                                },
                                |_| {},
                            );
                        },
                    );
                    if resp.clicked() {
                        ctrl.call_search = per.actor_label.clone();
                        ctrl.call_filter = CallFilter::All;
                        ctrl.tab = TrackerTab::Calls;
                    }
                },
            );
        }

        BreakdownKind::Workspaces => {
            let mut ws_dc: HashMap<&std::path::Path, LatestDisconnect> = HashMap::new();
            for ec in &r.recent_calls {
                ws_dc
                    .entry(ec.raw.workspace_dir.as_path())
                    .or_default()
                    .observe(&ec.raw);
            }
            show_breakdown_section_card(
                ui,
                p,
                BreakdownSection {
                    accent: Some(p.blue),
                    title: "Global Workspaces on This Machine",
                    subtitle: None,
                },
                &r.workspaces,
                |w| &w.metrics,
                |ui, _, ws, max_tok| {
                    let dc = ws_dc
                        .get(ws.dir.as_path())
                        .copied()
                        .unwrap_or_default()
                        .is_disconnect_block(&ws.metrics);
                    let is_true_quota_block = ws.quota_blocked_now && !dc;
                    let is_dc_block = ws.quota_blocked_now && dc;
                    let calls_detail = if ws.metrics.abandoned > 0
                        || ws.metrics.uncertain_calls > 0
                        || ws.metrics.rehearsals > 0
                        || ws.metrics.provider_failed > 0
                        || ws.metrics.rejected > 0
                        || ws.metrics.in_flight > 0
                    {
                        format!(
                            "{} {} ({})",
                            fmt_int(ws.metrics.calls),
                            plural(ws.metrics.calls, "call", "calls"),
                            format_call_subcounts(&ws.metrics, true),
                        )
                    } else {
                        format!(
                            "{} {}",
                            fmt_int(ws.metrics.calls),
                            plural(ws.metrics.calls, "call", "calls")
                        )
                    };
                    let bytes_part = fmt_raw_bytes_compact(&ws.metrics)
                        .map(|b| format!(" · {b}"))
                        .unwrap_or_default();
                    let acct_part = if ws.accounts_used.is_empty() {
                        String::new()
                    } else {
                        format!(" · {}", ws.accounts_used.join(", "))
                    };
                    let row = RowSummary {
                        metrics: &ws.metrics,
                        max_tok,
                        stat: if ws.metrics.calls == 0 {
                            "Idle in scope · 0 calls".to_owned()
                        } else {
                            format!(
                                "{} | Est. API equiv. {}",
                                fmt_row_billed(&ws.metrics, None, "Est."),
                                fmt_market_equiv_usd(
                                    ws.metrics.market_equiv_usd,
                                    ws.metrics.total_tokens,
                                    ws.metrics.unreported_token_calls,
                                ),
                            )
                        },
                        caption: format!(
                            "{}{acct_part} · {calls_detail} · {} tok · {} cache{bytes_part}",
                            fmt_span(ws.first_call_unix, ws.last_call_unix),
                            fmt_tokens_with_unknown(
                                ws.metrics.total_tokens,
                                ws.metrics.unreported_token_calls,
                            ),
                            fmt_cache_pct(ws.metrics.cache_hit_ratio()),
                        ),
                    };
                    plain_row(ui, is_true_quota_block, p, |ui| {
                        show_breakdown_row(
                            ui,
                            &row,
                            p,
                            |ui| {
                                ui.label(design::semibold(&ws.name, 12.5).color(p.text));
                                badge(
                                    ui,
                                    &format!(
                                        "{} {}",
                                        ws.work_count,
                                        plural(ws.work_count as u64, "task", "tasks")
                                    ),
                                    p.muted,
                                    p,
                                );
                                if is_true_quota_block {
                                    badge(ui, "429 QUOTA", p.coral, p);
                                } else if is_dc_block {
                                    badge(ui, "502 DISCONNECT", p.amber, p);
                                }
                                if ws.delegated_tasks > 0 {
                                    badge(
                                        ui,
                                        &format!(
                                            "{} {}",
                                            ws.delegated_tasks,
                                            plural(ws.delegated_tasks, "workcell", "workcells"),
                                        ),
                                        p.muted,
                                        p,
                                    );
                                }
                            },
                            |ui| {
                                if frameless_link(ui, "Open studio →", p.teal, p) {
                                    actions.push(TrackerAction::OpenWorkspace(ws.dir.clone()));
                                }
                                if frameless_link(ui, "Filter scope", p.accent, p) {
                                    ctrl.scope = TrackerScope::Workspace(ws.dir.clone());
                                    ctrl.tab = TrackerTab::Overview;
                                    ctrl.recompute();
                                }
                            },
                        );
                    });
                },
            );
        }

        BreakdownKind::Providers => {
            let mut prov_dc: HashMap<&str, LatestDisconnect> = HashMap::new();
            for ec in &r.recent_calls {
                prov_dc
                    .entry(ec.raw.provider_label.as_str())
                    .or_default()
                    .observe(&ec.raw);
            }
            show_breakdown_section_card(
                ui,
                p,
                BreakdownSection {
                    accent: Some(p.teal),
                    title: "Providers & Health Status",
                    subtitle: None,
                },
                &r.providers,
                |pr| &pr.metrics,
                |ui, _, prov, max_tok| {
                    let dc = prov_dc
                        .get(prov.provider_label.as_str())
                        .copied()
                        .unwrap_or_default()
                        .is_disconnect_block(&prov.metrics);
                    let is_true_quota_block = prov.quota_blocked_now && !dc;
                    let is_dc_block = prov.quota_blocked_now && dc;
                    let calls_detail = if prov.metrics.abandoned > 0
                        || prov.metrics.uncertain_calls > 0
                        || prov.metrics.rehearsals > 0
                        || prov.metrics.provider_failed > 0
                        || prov.metrics.rejected > 0
                        || prov.metrics.in_flight > 0
                    {
                        format!(
                            "{} {} ({})",
                            fmt_int(prov.metrics.calls),
                            plural(prov.metrics.calls, "call", "calls"),
                            format_call_subcounts(&prov.metrics, true),
                        )
                    } else {
                        format!(
                            "{} {}",
                            fmt_int(prov.metrics.calls),
                            plural(prov.metrics.calls, "call", "calls")
                        )
                    };
                    let bytes_part = fmt_raw_bytes_compact(&prov.metrics)
                        .map(|b| format!(" · {b}"))
                        .unwrap_or_default();
                    let prov_billed = if prov.billing_mode == BillingMode::ColabCompute
                        && prov.metrics.actual_billed_usd <= 1e-9
                        && !prov.metrics.has_unknown_cost()
                        && r.colab_summary.estimated_cu_burned > 0.005
                    {
                        format!(
                            "No direct USD API · ~{:.2} CU",
                            r.colab_summary.estimated_cu_burned,
                        )
                    } else {
                        fmt_row_billed(&prov.metrics, Some(prov.billing_mode), "Est. API")
                    };
                    let row = RowSummary {
                        metrics: &prov.metrics,
                        max_tok,
                        stat: if prov.metrics.calls == 0 {
                            "Idle in scope · 0 calls".to_owned()
                        } else {
                            format!(
                                "{prov_billed} | Est. API equiv. {}",
                                fmt_market_equiv_usd(
                                    prov.metrics.market_equiv_usd,
                                    prov.metrics.total_tokens,
                                    prov.metrics.unreported_token_calls,
                                ),
                            )
                        },
                        caption: format!(
                            "{calls_detail} · {} tok · Cache {} · Net cache {}{bytes_part}",
                            fmt_tokens_with_unknown(
                                prov.metrics.total_tokens,
                                prov.metrics.unreported_token_calls,
                            ),
                            fmt_cache_pct(prov.metrics.cache_hit_ratio()),
                            fmt_net_cache_savings(&prov.metrics),
                        ),
                    };
                    plain_row(ui, is_true_quota_block, p, |ui| {
                        show_breakdown_row(
                            ui,
                            &row,
                            p,
                            |ui| {
                                ui.label(
                                    design::semibold(&prov.provider_label, 12.5).color(p.text),
                                );
                                badge(
                                    ui,
                                    prov.billing_mode.short_badge(),
                                    billing_color(prov.billing_mode, p),
                                    p,
                                );
                                if prov.billing_mode == BillingMode::ColabCompute {
                                    if let Some(bal) = r.colab_summary.live_balance_cu {
                                        badge(ui, &format!("{bal:.1} CU left"), p.blue, p);
                                    }
                                }
                                badge(ui, &fmt_utc_datetime(prov.last_call_unix), p.muted, p);
                                if is_true_quota_block {
                                    badge(ui, "QUOTA BLOCKED", p.coral, p);
                                } else if is_dc_block {
                                    badge(ui, "502 DISCONNECT", p.amber, p);
                                } else if let Some(code) = prov.last_status {
                                    badge(
                                        ui,
                                        &format!("HTTP {code}"),
                                        if code == 200 { p.green } else { p.amber },
                                        p,
                                    );
                                }
                                if let Some(snap) = super::match_fabric_surface(
                                    &r.fabric_surfaces,
                                    &prov.provider_label,
                                    prov.billing_mode,
                                ) {
                                    let tip_ctx = super::fabric_tooltip_ctx(r, &snap.surface_slug);
                                    super::paint_surface_safety_badges(ui, snap, &tip_ctx, p);
                                }
                            },
                            |_| {},
                        );
                        if let Some(err) = &prov.last_error {
                            ui.add_space(3.0);
                            let err_tone = if is_dc_block { p.amber } else { p.coral };
                            ui.label(
                                RichText::new(clip_str(err, 140))
                                    .monospace()
                                    .size(11.0)
                                    .color(p.ink_on(err_tone, p.field)),
                            );
                        }
                    });
                },
            );
        }
    }
}
