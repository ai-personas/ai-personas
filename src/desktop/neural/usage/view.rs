//! Receipt Audit forensic view: Audit Coverage & Integrity Strip,
//! Reasoning receipts, Text supplied to verified calls, Local tool results,
//! and shared usage cards/pills.

use super::super::{
    card, counted, design, excerpt, number, persona_color, s, section, theme, widgets, PURPLE, TEAL,
};
use super::{
    calls::{call_list, CallFilterCache, CallListData, CallListState},
    stats::{
        connection, counted_value, format_measure, format_measure_json, format_ms,
        format_ms_human, format_usd_micro, human_bytes, persona_name, ActivityStats, KindStats,
        PersonaIndex,
    },
};
use crate::desktop::fmt as desktop_fmt;
use eframe::egui::{self, Color32, FontId, RichText, Stroke, Ui};
use serde_json::Value;
use std::collections::BTreeMap;

pub(super) fn draw_activity_picker(
    ui: &mut Ui,
    work: &mut String,
    activities: &[(String, String)],
    picker_w: f32,
    wide: bool,
) {
    let p = theme::palette(ui);
    let text_limit = if wide { 52 } else { 36 };
    let dropdown_limit = if wide { 64 } else { 48 };
    let full_title = activities
        .iter()
        .find(|(id, _)| id == work)
        .map(|(_, t)| t.as_str());
    let current = full_title
        .map(|t| widgets::short_text(t, text_limit))
        .unwrap_or_else(|| "Choose activity…".into());
    ui.scope(|ui| {
        let w = &mut ui.visuals_mut().widgets;
        w.inactive.weak_bg_fill = p.panel;
        w.inactive.bg_fill = p.panel;
        w.inactive.bg_stroke = Stroke::new(1.0_f32, p.border);
        let combo = egui::ComboBox::from_id_salt("usage-activity-picker")
            .selected_text(current)
            .width(picker_w)
            .truncate()
            .show_ui(ui, |ui| {
                for (id, title) in activities {
                    ui.selectable_value(
                        work,
                        id.clone(),
                        widgets::short_text(title, dropdown_limit),
                    )
                    .on_hover_text(title);
                }
            });
        let resp = combo
            .response
            .on_hover_cursor(egui::CursorIcon::PointingHand);
        if let Some(title) = full_title {
            resp.on_hover_text(title);
        }
    });
}

struct FactCardSpec<'a> {
    label: &'a str,
    header_pill: Option<(String, Color32, String)>,
    detail: String,
    detail_hover: String,
    color: Color32,
    sub_lines: &'a [String],
    sub_hover: Option<String>,
}

fn fact_rich(ui: &mut Ui, spec: &FactCardSpec<'_>) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let ink = p.ink(spec.color);
    let resp = card(ui)
        .corner_radius(8)
        .stroke(Stroke::new(1.0_f32, p.border))
        .inner_margin(egui::Margin::symmetric(12, 10))
        .shadow(p.shadow())
        .show(ui, |ui| {
            let inner_w = (ui.available_width() - 2.0_f32).max(0.0_f32);
            ui.set_min_width(inner_w);
            ui.set_max_width(inner_w);
            ui.horizontal(|ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(spec.label.to_uppercase())
                            .monospace()
                            .size(10.0_f32)
                            .color(p.muted)
                            .extra_letter_spacing(0.9_f32),
                    )
                    .truncate(),
                );
                if let Some((pill_txt, pill_tone, pill_tip)) = &spec.header_pill {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        pill(ui, pill_txt, *pill_tone, 0.0_f32).on_hover_text(pill_tip);
                    });
                }
            });
            ui.add_space(2.0_f32);
            ui.add(
                egui::Label::new(
                    design::semibold(spec.detail.as_str(), theme::DISPLAY_TEXT).color(ink),
                )
                .truncate(),
            )
            .on_hover_text(spec.detail_hover.as_str());
            let row_h = ui
                .ctx()
                .fonts_mut(|f| f.row_height(&FontId::proportional(11.5_f32)));
            for line in spec.sub_lines {
                if line.trim().is_empty() {
                    ui.allocate_space(egui::vec2(0.0_f32, row_h));
                } else {
                    let lbl = ui.add(
                        egui::Label::new(RichText::new(line).size(11.5_f32).color(p.muted))
                            .truncate(),
                    );
                    if let Some(tip) = spec.sub_hover.as_deref() {
                        lbl.on_hover_text(tip);
                    } else {
                        lbl.on_hover_text(line);
                    }
                }
            }
        })
        .response;
    design::specimen_card_chrome(ui.painter(), resp.rect, 8.0_f32, Some(spec.color), p, dark);
}

pub(super) fn fact(ui: &mut Ui, label: &str, detail: String, color: Color32, sub: Option<&str>) {
    let sub_lines: Vec<String> = sub.map(|s| vec![s.to_owned()]).unwrap_or_default();
    let detail_hover = if detail == "—" {
        "No calls yet".to_owned()
    } else {
        detail.clone()
    };
    fact_rich(
        ui,
        &FactCardSpec {
            label,
            header_pill: None,
            detail,
            detail_hover,
            color,
            sub_lines: &sub_lines,
            sub_hover: None,
        },
    );
}

fn reasoning_receipts(
    ui: &mut Ui,
    report: &Value,
    personas: &PersonaIndex,
    sigils: &BTreeMap<String, design::PersonaSigilSpec>,
) -> Option<String> {
    let p = theme::palette(ui);
    let rows = report["reasoning_receipts"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    ui.label(design::semibold("Reasoning receipts", theme::SUBHEADING_TEXT).color(p.text));
    ui.small("Accepted decisions with verified inputs. Model and effort are provider reports, not current settings.");
    let mut open = None;
    card(ui).show(ui, |ui| {
        if rows.is_empty() {
            ui.weak("No matching receipts yet. Pending and unsuccessful calls remain in the call list.");
        }
        for (i, row) in rows.iter().enumerate() {
            if i != 0 {
                ui.separator();
            }
            ui.push_id(s(row, "last_invocation"), |ui| {
                let actor = s(row, "actor");
                let name = persona_name(personas, actor);
                ui.horizontal_top(|ui| {
                    let (mark, hover) =
                        ui.allocate_exact_size(egui::Vec2::splat(34.0_f32), egui::Sense::hover());
                    let fallback = design::PersonaSigilSpec::seeded(actor);
                    let spec = sigils.get(actor).unwrap_or(&fallback);
                    design::persona_sigil(ui, mark, name, persona_color(actor), spec);
                    hover.on_hover_text(actor);
                    ui.vertical(|ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(design::semibold(name, theme::SUBHEADING_TEXT).color(p.text))
                                .on_hover_text(actor);
                            let count = row["calls"].as_u64().unwrap_or_default();
                            ui.weak(counted(count, "call", "calls"));
                            let last_inv = s(row, "last_invocation");
                            if ui
                                .link("Receipt ↗")
                                .on_hover_ui(|ui| {
                                    ui.label(format!(
                                        "Open the most recently prepared call in this group\n{last_inv}"
                                    ));
                                })
                                .clicked()
                            {
                                open = row["last_receipt"].as_str().map(str::to_owned);
                            }
                        });
                        ui.horizontal_wrapped(|ui| {
                            let model = row["reported_model"].as_str().unwrap_or("Model unknown");
                            ui.label(design::mono_bold(model, theme::MONO_TEXT).color(p.text))
                                .on_hover_text(model);
                            theme::badge(
                                ui,
                                row["reported_effort"]
                                    .as_str()
                                    .unwrap_or("Effort unknown"),
                                p.muted,
                            );
                            ui.small(connection(row))
                                .on_hover_text(s(row, "transport_profile"));
                        });
                    });
                });
            });
        }
    });
    open
}

pub(super) fn pill(ui: &mut Ui, text: &str, color: Color32, min_width: f32) -> egui::Response {
    let ink = theme::palette(ui).ink(color);
    let galley = egui::WidgetText::from(design::mono_bold(text, 11.5_f32).color(ink))
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Small,
        );
    let pad_x = 7.0_f32;
    let pad_y = 2.0_f32;
    let width = (galley.size().x + pad_x * 2.0_f32).max(min_width);
    let height = (galley.size().y + pad_y * 2.0_f32).max(18.0_f32);
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let radius = height * 0.5_f32;
    ui.painter()
        .rect_filled(rect, radius, ink.gamma_multiply(0.11_f32));
    ui.painter().rect_stroke(
        rect,
        radius,
        Stroke::new(0.75_f32, ink.gamma_multiply(0.30_f32)),
        egui::StrokeKind::Inside,
    );
    let pos = egui::pos2(
        rect.center().x - galley.size().x * 0.5_f32,
        rect.center().y - galley.size().y * 0.5_f32,
    );
    ui.painter().galley(pos, galley, ink);
    response
}

pub(super) fn quiet_chip_resp(ui: &mut Ui, label: &str) -> egui::Response {
    let p = theme::palette(ui);
    ui.scope(|ui| {
        ui.spacing_mut().button_padding = egui::vec2(6.0_f32, 2.0_f32);
        let btn = egui::Button::new(RichText::new(label).size(11.0_f32).color(p.muted))
            .fill(p.field)
            .stroke(Stroke::new(0.8_f32, p.hairline))
            .corner_radius(5)
            .min_size(egui::vec2(0.0_f32, 20.0_f32))
            .wrap_mode(egui::TextWrapMode::Extend);
        ui.add(btn).on_hover_cursor(egui::CursorIcon::PointingHand)
    })
    .inner
}

pub(super) fn quiet_chip(ui: &mut Ui, label: &str, hover: &str) -> bool {
    quiet_chip_resp(ui, label).on_hover_text(hover).clicked()
}

pub(super) struct ActivityViewCtx<'a> {
    pub(super) work: &'a str,
    pub(super) report: &'a Value,
    pub(super) report_ptr: usize,
    pub(super) stats: &'a ActivityStats,
    pub(super) verifying: bool,
    pub(super) personas: &'a PersonaIndex,
    pub(super) sigils: &'a BTreeMap<String, design::PersonaSigilSpec>,
    pub(super) workspace_assessments: usize,
}

pub(super) struct ActivityViewState<'a> {
    pub(super) selected_call: &'a mut Option<String>,
    pub(super) gaps_only: &'a mut bool,
    pub(super) call_filter: &'a mut String,
    pub(super) filter_cache: &'a mut CallFilterCache,
}

fn paint_audit_integrity_strip(
    ui: &mut Ui,
    ctx: &ActivityViewCtx<'_>,
    state: &mut ActivityViewState<'_>,
    calls: &[Value],
) {
    let report = ctx.report;
    let stats = ctx.stats;
    let verifying = ctx.verifying;
    let workspace_assessments = ctx.workspace_assessments;
    let selected_call = &mut *state.selected_call;
    let gaps_only = &mut *state.gaps_only;
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let totals = &report["totals"];
    let call_count = stats.call_count;
    let partial_window = verifying && stats.loaded_calls < call_count;
    let sampled_calls = if partial_window {
        stats.loaded_calls
    } else {
        call_count
    };
    let no_calls = call_count == 0;
    let gaps = stats.gaps;
    if gaps == 0 {
        *gaps_only = false;
    }

    let tok_reported = totals["total_tokens"]["reported"].as_u64().unwrap_or(0);
    let verified_opt = report["verified_completed_inputs"].as_u64();
    let verified_inputs = verified_opt.unwrap_or(0);
    let cost = &totals["actual_cost_microusd"];
    let cost_sum = cost["sum"].as_u64();
    let cost_reported = cost["reported"].as_u64().unwrap_or(0);
    let cost_missing = cost["missing"].as_u64().unwrap_or(0);

    let (status_text, status_tone) = if no_calls {
        ("NO CALLS YET".to_owned(), p.muted)
    } else if verifying && verified_opt.is_none() {
        ("VERIFYING…".to_owned(), TEAL)
    } else if gaps == 0 && verified_inputs >= call_count {
        ("100% VERIFIED".to_owned(), theme::GREEN)
    } else {
        (
            format!("{}/{} VERIFIED", number(verified_inputs), number(call_count)),
            if gaps > 0 { p.amber } else { TEAL },
        )
    };

    let tok_tone = if no_calls {
        p.muted
    } else if tok_reported >= sampled_calls && sampled_calls > 0 {
        theme::GREEN
    } else if tok_reported > 0 {
        p.amber
    } else {
        p.coral
    };
    let ver_tone = if no_calls {
        p.muted
    } else if verifying && verified_opt.is_none() {
        TEAL
    } else if verified_inputs >= call_count && call_count > 0 {
        theme::GREEN
    } else if verified_inputs > 0 {
        p.amber
    } else {
        p.coral
    };
    let (charge_val, charge_tone) = {
        let formatted = format_measure_json(cost, format_usd_micro);
        if cost_sum.is_some() && cost_reported > 0 {
            let suffix = if cost_missing == 0 && sampled_calls > 0 {
                format!(" ({}/{})", number(cost_reported), number(sampled_calls))
            } else {
                String::new()
            };
            (format!("{formatted}{suffix}"), p.amber)
        } else {
            (formatted, p.muted)
        }
    };

    let strip = card(ui)
        .corner_radius(8)
        .stroke(Stroke::new(1.0_f32, p.border))
        .inner_margin(egui::Margin::symmetric(12, 9))
        .shadow(p.shadow())
        .show(ui, |ui| {
            ui.set_min_width((ui.available_width() - 2.0_f32).max(0.0_f32));
            // Top bar: title + status pill on left, prominent `Inspect reporting gaps · N` toggle on right
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0_f32;
                ui.label(
                    RichText::new("AUDIT COVERAGE & INTEGRITY")
                        .monospace()
                        .size(10.5_f32)
                        .color(p.muted)
                        .extra_letter_spacing(0.85_f32),
                );
                pill(ui, &status_text, status_tone, 52.0_f32);
                if gaps > 0 {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let accent = p.ink(theme::ACCENT);
                        let label = if *gaps_only {
                            "← Full audit report".to_owned()
                        } else {
                            format!("Inspect reporting gaps · {}", number(gaps as u64))
                        };
                        let button = egui::Button::new(
                            design::semibold(label, 12.0_f32)
                                .color(if *gaps_only { p.text } else { accent }),
                        )
                        .fill(if *gaps_only { p.selection } else { p.header })
                        .stroke(Stroke::new(
                            1.0_f32,
                            if *gaps_only {
                                p.accent
                            } else {
                                p.border.lerp_to_gamma(accent, 0.45_f32)
                            },
                        ))
                        .corner_radius(6.0_f32);
                        if ui
                            .add(button)
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(if *gaps_only {
                                "Return to the full forensic audit report"
                            } else {
                                "Filter call receipts to calls missing token counts or verified inputs"
                            })
                            .clicked()
                        {
                            *gaps_only = !*gaps_only;
                            *selected_call = if *gaps_only && gaps == 1 {
                                stats
                                    .gap_indices
                                    .first()
                                    .and_then(|&idx| calls.get(idx))
                                    .and_then(|c| c["id"].as_str())
                                    .map(str::to_owned)
                            } else {
                                None
                            };
                        }
                    });
                }
            });

            ui.add_space(6.0_f32);

            // Crisp single-strip coverage & integrity metrics
            let tok_str = if no_calls {
                "—".to_owned()
            } else {
                format!("{}/{}", number(tok_reported), number(sampled_calls))
            };
            let ver_str = if no_calls {
                "—".to_owned()
            } else if verifying && verified_opt.is_none() {
                "Verifying…".to_owned()
            } else {
                format!("{}/{}", number(verified_inputs), number(call_count))
            };
            let ab_suffix = if stats.abandoned_count > 0 {
                format!(" · {} abandoned", number(stats.abandoned_count))
            } else {
                String::new()
            };
            let kinds_str = format!(
                "Turns {} · Init {} · Blind Twin {}{ab_suffix}",
                number(stats.ordinary_turns.count),
                number(stats.birth_init.count),
                number(stats.blind_twin.count),
            );

            let metric_job = |label: &str, val: &str, tone: Color32| {
                let mut job = egui::text::LayoutJob::default();
                job.append(
                    label,
                    0.0_f32,
                    egui::TextFormat {
                        font_id: FontId::proportional(11.5_f32),
                        color: p.muted,
                        ..Default::default()
                    },
                );
                job.append(
                    val,
                    5.0_f32,
                    egui::TextFormat {
                        font_id: FontId::new(12.0_f32, theme::font_mono_bold()),
                        color: p.ink(tone),
                        ..Default::default()
                    },
                );
                job
            };

            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(10.0_f32, 4.0_f32);

                ui.label(metric_job("Tokens reported", &tok_str, tok_tone))
                    .on_hover_ui(|ui| {
                        let inp_rep = totals["input_tokens"]["reported"].as_u64().unwrap_or(0);
                        let cac_rep = totals["cached_input_tokens"]["reported"]
                            .as_u64()
                            .unwrap_or(0);
                        let out_rep = totals["output_tokens"]["reported"].as_u64().unwrap_or(0);
                        ui.label(format!(
                            "Provider usage receipt coverage ({} sampled):\nTotal: {}/{}\nInput: {}/{}\nCached input: {}/{}{}\nOutput: {}/{}",
                            counted(sampled_calls, "call", "calls"),
                            number(tok_reported),
                            number(sampled_calls),
                            number(inp_rep),
                            number(sampled_calls),
                            number(cac_rep),
                            number(sampled_calls),
                            if stats.all_local_non_caching {
                                " (local non-caching transport)"
                            } else {
                                ""
                            },
                            number(out_rep),
                            number(sampled_calls),
                        ));
                    });

                ui.label(
                    RichText::new("·")
                        .size(11.5_f32)
                        .color(p.muted_subtle()),
                );

                ui.label(metric_job("Inputs verified", &ver_str, ver_tone))
                    .on_hover_ui(|ui| {
                        ui.label(format!(
                            "Completed calls whose recorded input snapshot SHA-256 matches the provider receipt audit: {} of {}.",
                            number(verified_inputs),
                            counted(call_count, "call", "calls"),
                        ));
                    });

                ui.label(
                    RichText::new("·")
                        .size(11.5_f32)
                        .color(p.muted_subtle()),
                );

                ui.label(metric_job("Billed USD", &charge_val, charge_tone))
                    .on_hover_ui(|ui| {
                        if let Some(micro) = cost_sum.filter(|_| cost_reported > 0) {
                            let usd = micro as f64 / 1_000_000.0_f64;
                            ui.label(format!(
                                "Provider-reported billed charge: ${usd:.6} USD\nReported on {} of {} sampled · Unmeasured on {}.",
                                counted(cost_reported, "call", "calls"),
                                number(sampled_calls),
                                counted(cost_missing, "call", "calls"),
                            ));
                        } else {
                            ui.label("Provider receipts did not report per-call monetary charge (unknown — does not mean calls were $0).");
                        }
                    });

                ui.label(
                    RichText::new("·")
                        .size(11.5_f32)
                        .color(p.muted_subtle()),
                );

                ui.label(
                    RichText::new(&kinds_str)
                        .monospace()
                        .size(11.5_f32)
                        .color(p.text),
                )
                .on_hover_ui(|ui| {
                    let kind_line = |label: &str, ks: &KindStats| -> String {
                        if ks.count == 0 {
                            format!("{label}: 0 calls · — (unrun)")
                        } else {
                            format!(
                                "{label}: {} · Bytes {} · Tokens {} · Time {} · USD {}",
                                counted(ks.count, "call", "calls"),
                                format_measure(&ks.request_bytes, human_bytes),
                                format_measure(&ks.total_tokens, |n| {
                                    format!("{} tok", desktop_fmt::compact_tokens(n))
                                }),
                                format_measure(&ks.elapsed_ms, format_ms_human),
                                format_measure(&ks.cost_microusd, format_usd_micro),
                            )
                        }
                    };
                    let mut lines = vec![
                        kind_line("Ordinary turns", &stats.ordinary_turns),
                        kind_line("Birth init", &stats.birth_init),
                        kind_line("Blind Twin", &stats.blind_twin),
                    ];
                    if stats.abandoned_count > 0 {
                        lines.push(format!(
                            "Abandoned / incomplete calls: {}",
                            number(stats.abandoned_count)
                        ));
                    }
                    if stats.blind_twin.count == 0 && workspace_assessments > 0 {
                        lines.push(format!(
                            "Workspace-wide Blind Twin rehearsals: {} (inspect in Character Lab)",
                            number(workspace_assessments as u64)
                        ));
                    }
                    ui.label(lines.join("\n"));
                });
            });

            // Compact 4px integrity coverage bar (green verified vs amber gaps)
            if call_count > 0 && verified_opt.is_some() {
                ui.add_space(6.0_f32);
                let (bar, _) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width().max(60.0_f32), 4.0_f32),
                    egui::Sense::hover(),
                );
                if dark {
                    ui.painter().rect_filled(bar, 2.0_f32, p.field);
                } else {
                    ui.painter().rect(
                        bar,
                        2.0_f32,
                        p.plinth,
                        Stroke::new(0.75_f32, p.border),
                        egui::StrokeKind::Inside,
                    );
                }
                let ver_frac = (verified_inputs as f64 / call_count as f64).clamp(0.0, 1.0) as f32;
                let ver_w = (bar.width() * ver_frac).min(bar.width());
                if ver_w >= 1.5_f32 {
                    ui.painter().rect_filled(
                        egui::Rect::from_min_size(bar.min, egui::vec2(ver_w, bar.height())),
                        2.0_f32,
                        p.ink(theme::GREEN).gamma_multiply(0.88_f32),
                    );
                }
                if gaps > 0 && ver_w < bar.width() {
                    let rem_w = bar.width() - ver_w;
                    if rem_w >= 1.5_f32 {
                        ui.painter().rect_filled(
                            egui::Rect::from_min_max(
                                egui::pos2(bar.left() + ver_w, bar.top()),
                                bar.max,
                            ),
                            2.0_f32,
                            p.ink(p.amber).gamma_multiply(0.70_f32),
                        );
                    }
                }
            }
        });
    design::specimen_card_chrome(
        ui.painter(),
        strip.response.rect,
        8.0_f32,
        Some(status_tone),
        p,
        dark,
    );
}

fn fmt_compact_tok_json(v: &Value) -> String {
    let reported = v["reported"].as_u64().unwrap_or(0);
    match v["sum"].as_u64() {
        Some(sum) if reported > 0 => desktop_fmt::compact_tokens(sum),
        _ => "unknown".to_owned(),
    }
}

fn fmt_compact_bytes_json(v: &Value) -> String {
    let reported = v["reported"].as_u64().unwrap_or(0);
    match v["sum"].as_u64() {
        Some(sum) if reported > 0 => human_bytes(sum),
        _ => "unknown".to_owned(),
    }
}

fn paint_four_unit_meter(ui: &mut Ui, report: &Value, stats: &ActivityStats, verifying: bool) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let totals = &report["totals"];
    let sampled_calls = if verifying && stats.loaded_calls < stats.call_count {
        stats.loaded_calls
    } else {
        stats.call_count
    };

    let req_bytes = &totals["request_bytes"];
    let prompt_bytes = &totals["prompt_bytes"];
    let schema_bytes = &totals["response_schema_bytes"];
    let total_tokens = &totals["total_tokens"];
    let input_tokens = &totals["input_tokens"];
    let cached_tokens = &totals["cached_input_tokens"];
    let output_tokens = &totals["output_tokens"];
    let elapsed_ms = &totals["elapsed_ms"];
    let cost = &totals["actual_cost_microusd"];

    // 1. RAW BYTES
    let req_rep = req_bytes["reported"].as_u64().unwrap_or(0);
    let req_miss = req_bytes["missing"].as_u64().unwrap_or(0);
    let req_sum = req_bytes["sum"].as_u64().unwrap_or(0);
    let bytes_pill = (req_rep > 0 && req_miss > 0).then(|| {
        (
            format!("+ {} unk", number(req_miss)),
            p.amber,
            format!("{} calls missing request byte size", number(req_miss)),
        )
    });
    let bytes_val = if req_rep > 0 {
        human_bytes(req_sum)
    } else if sampled_calls == 0 {
        "—".to_owned()
    } else {
        "unknown".to_owned()
    };
    let bytes_hover = if req_rep > 0 {
        format!(
            "{} bytes across {}/{} sampled calls",
            number(req_sum),
            number(req_rep),
            number(sampled_calls)
        )
    } else {
        "No request byte measurements".to_owned()
    };
    let bytes_sub_lines = [
        format!("Prompt {}", fmt_compact_bytes_json(prompt_bytes)),
        format!("Schema {}", fmt_compact_bytes_json(schema_bytes)),
    ];
    let bytes_sub_hover = format!(
        "Prompt: {}\nSchema: {}",
        format_measure_json(prompt_bytes, human_bytes),
        format_measure_json(schema_bytes, human_bytes),
    );

    // 2. TOKENS (`+ N unknown` moved into header pill; compact headline + 2-line subline never clip)
    let tok_rep = total_tokens["reported"].as_u64().unwrap_or(0);
    let tok_miss = total_tokens["missing"].as_u64().unwrap_or(0);
    let tok_sum = total_tokens["sum"].as_u64().unwrap_or(0);
    let tok_pill = (tok_miss > 0 && sampled_calls > 0).then(|| {
        (
            format!("+ {} unknown", number(tok_miss)),
            p.amber,
            format!(
                "{} of {} sampled calls did not report token counts.",
                number(tok_miss),
                number(sampled_calls)
            ),
        )
    });
    let tok_val = if tok_rep > 0 {
        format!("{} tok", desktop_fmt::compact_tokens(tok_sum))
    } else if sampled_calls == 0 {
        "—".to_owned()
    } else {
        "unknown".to_owned()
    };
    let tok_hover = if tok_rep > 0 {
        format!(
            "{} total tokens ({}/{} calls reported · {} unmeasured)",
            number(tok_sum),
            number(tok_rep),
            number(sampled_calls),
            number(tok_miss),
        )
    } else {
        "No provider token counts reported".to_owned()
    };
    let tok_sub_lines = [
        format!(
            "In {} · Out {}",
            fmt_compact_tok_json(input_tokens),
            fmt_compact_tok_json(output_tokens),
        ),
        if tok_miss > 0 {
            format!(
                "Cached {} · {} unmeasured",
                fmt_compact_tok_json(cached_tokens),
                number(tok_miss),
            )
        } else {
            format!("Cached {}", fmt_compact_tok_json(cached_tokens))
        },
    ];
    let tok_sub_hover = format!(
        "Input: {}\nCached input: {}\nOutput: {}\nUnmeasured calls: {}",
        format_measure_json(input_tokens, number),
        format_measure_json(cached_tokens, number),
        format_measure_json(output_tokens, number),
        number(tok_miss),
    );

    // 3. WALL-CLOCK (human-readable primary `2h 11m 38s` + exact ms subline `7,897,566 ms · 139/139 measured`)
    let ms_rep = elapsed_ms["reported"].as_u64().unwrap_or(0);
    let ms_miss = elapsed_ms["missing"].as_u64().unwrap_or(0);
    let ms_sum = elapsed_ms["sum"].as_u64().unwrap_or(0);
    let ms_pill = (ms_rep > 0 && ms_miss > 0).then(|| {
        (
            format!("+ {} unk", number(ms_miss)),
            p.amber,
            format!("{} calls missing wall-clock elapsed_ms", number(ms_miss)),
        )
    });
    let ms_val = if ms_rep > 0 {
        format_ms_human(ms_sum)
    } else if sampled_calls == 0 {
        "—".to_owned()
    } else {
        "unknown".to_owned()
    };
    let ms_hover = if ms_rep > 0 {
        format!(
            "{} ms total wall-clock across {}/{} sampled calls",
            number(ms_sum),
            number(ms_rep),
            number(sampled_calls)
        )
    } else {
        "No wall-clock timing reported".to_owned()
    };
    let ms_sub_lines = if sampled_calls == 0 {
        ["No calls yet".to_owned(), String::new()]
    } else if ms_rep > 0 {
        [
            format!(
                "{} ms · {}/{} measured",
                number(ms_sum),
                number(ms_rep),
                number(sampled_calls),
            ),
            format!("Avg {}/call", format_ms_human(ms_sum / ms_rep)),
        ]
    } else {
        [
            format!("0/{} measured", number(sampled_calls)),
            String::new(),
        ]
    };

    // 4. BILLED USD
    let usd_rep = cost["reported"].as_u64().unwrap_or(0);
    let usd_miss = cost["missing"].as_u64().unwrap_or(0);
    let usd_sum = cost["sum"].as_u64().unwrap_or(0);
    let usd_pill = (usd_rep > 0 && usd_miss > 0).then(|| {
        (
            format!("+ {} unk", number(usd_miss)),
            p.amber,
            format!("{} calls did not report USD charge", number(usd_miss)),
        )
    });
    let usd_val = if usd_rep > 0 {
        format_usd_micro(usd_sum)
    } else if sampled_calls == 0 {
        "—".to_owned()
    } else {
        "unknown".to_owned()
    };
    let usd_hover = if usd_rep > 0 {
        format!(
            "${:.6} USD reported on {}/{} sampled calls ({} unmeasured)",
            usd_sum as f64 / 1_000_000.0_f64,
            number(usd_rep),
            number(sampled_calls),
            number(usd_miss),
        )
    } else {
        "Provider receipts did not report per-call USD charges (unknown ≠ $0)".to_owned()
    };
    let usd_sub_lines = if usd_rep == 0 {
        [
            "Provider-reported only".to_owned(),
            "unknown ≠ $0".to_owned(),
        ]
    } else {
        [
            format!(
                "Reported {}/{} sampled",
                number(usd_rep),
                number(sampled_calls)
            ),
            if usd_miss > 0 {
                format!("{} unmeasured", number(usd_miss))
            } else {
                "100% cost-reported".to_owned()
            },
        ]
    };

    let specs = [
        FactCardSpec {
            label: "Raw bytes",
            header_pill: bytes_pill,
            detail: bytes_val,
            detail_hover: bytes_hover,
            color: TEAL,
            sub_lines: &bytes_sub_lines,
            sub_hover: Some(bytes_sub_hover),
        },
        FactCardSpec {
            label: "Tokens",
            header_pill: tok_pill,
            detail: tok_val,
            detail_hover: tok_hover,
            color: theme::BLUE,
            sub_lines: &tok_sub_lines,
            sub_hover: Some(tok_sub_hover),
        },
        FactCardSpec {
            label: "Wall-clock",
            header_pill: ms_pill,
            detail: ms_val,
            detail_hover: ms_hover,
            color: PURPLE,
            sub_lines: &ms_sub_lines,
            sub_hover: None,
        },
        FactCardSpec {
            label: "Billed USD",
            header_pill: usd_pill,
            detail: usd_val,
            detail_hover: usd_hover,
            color: p.amber,
            sub_lines: &usd_sub_lines,
            sub_hover: None,
        },
    ];

    let avail_w = ui.available_width();
    if avail_w >= 760.0_f32 {
        ui.columns(4, |cols| {
            for (i, col) in cols.iter_mut().enumerate() {
                fact_rich(col, &specs[i]);
            }
        });
    } else if avail_w >= 420.0_f32 {
        ui.columns(2, |cols| {
            fact_rich(&mut cols[0], &specs[0]);
            fact_rich(&mut cols[1], &specs[1]);
        });
        ui.add_space(6.0_f32);
        ui.columns(2, |cols| {
            fact_rich(&mut cols[0], &specs[2]);
            fact_rich(&mut cols[1], &specs[3]);
        });
    } else {
        for (i, spec) in specs.iter().enumerate() {
            if i > 0 {
                ui.add_space(6.0_f32);
            }
            fact_rich(ui, spec);
        }
    }

    ui.add_space(8.0_f32);
    let rows: [(&str, &str, Color32, &KindStats); 3] = [
        ("Turn", "Ordinary turns", TEAL, &stats.ordinary_turns),
        ("Init", "Birth init", theme::BLUE, &stats.birth_init),
        ("Blind Twin", "Blind Twin", PURPLE, &stats.blind_twin),
    ];

    let attr_card = card(ui)
        .corner_radius(8)
        .stroke(Stroke::new(1.0_f32, p.border))
        .inner_margin(egui::Margin::symmetric(12, 9))
        .shadow(p.shadow())
        .show(ui, |ui| {
            ui.set_min_width((ui.available_width() - 2.0_f32).max(0.0_f32));
            section(
                ui,
                "4-unit attribution by call kind",
                "Separate units: raw bytes, tokens, wall-clock time, and billed USD",
            );
            egui::ScrollArea::horizontal()
                .id_salt("usage-four-unit-kind-scroll")
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    egui::Grid::new("usage-four-unit-kind-grid")
                        .num_columns(6)
                        .striped(true)
                        .spacing(egui::vec2(18.0_f32, 7.0_f32))
                        .min_col_width(64.0_f32)
                        .show(ui, |ui| {
                            for hdr in [
                                "CALL KIND",
                                "CALLS",
                                "RAW BYTES",
                                "TOKENS",
                                "WALL-CLOCK",
                                "BILLED USD",
                            ] {
                                ui.label(design::caption(hdr, p.muted));
                            }
                            ui.end_row();

                            for (tag, label, tone, ks) in rows {
                                let unrun = ks.count == 0;
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                                    design::pill_tag(
                                        ui,
                                        tag,
                                        if unrun { p.muted } else { tone },
                                        false,
                                        true,
                                    );
                                    ui.label(
                                        design::semibold(label, 12.0_f32)
                                            .color(if unrun { p.muted } else { p.text }),
                                    );
                                });
                                ui.label(
                                    RichText::new(counted(ks.count, "call", "calls"))
                                        .monospace()
                                        .size(11.5_f32)
                                        .color(p.muted),
                                );

                                if unrun {
                                    for _ in 0..4 {
                                        ui.label(
                                            RichText::new("— (unrun)")
                                                .monospace()
                                                .size(11.5_f32)
                                                .color(p.muted),
                                        )
                                        .on_hover_text(
                                            "No calls of this kind ran in this activity.",
                                        );
                                    }
                                    ui.end_row();
                                    continue;
                                }

                                // Col 3: Raw bytes
                                let (bytes_txt, bytes_col) = if ks.request_bytes.reported == 0 {
                                    ("unknown".to_owned(), p.ink(p.amber))
                                } else if ks.request_bytes.missing > 0 {
                                    (
                                        format!(
                                            "{} (+{} unk)",
                                            human_bytes(ks.request_bytes.sum),
                                            number(ks.request_bytes.missing)
                                        ),
                                        p.text,
                                    )
                                } else {
                                    (human_bytes(ks.request_bytes.sum), p.text)
                                };
                                ui.label(
                                    RichText::new(bytes_txt)
                                        .monospace()
                                        .size(11.5_f32)
                                        .color(bytes_col),
                                )
                                .on_hover_text(format_measure(&ks.request_bytes, |b| {
                                    format!("{} ({} B)", human_bytes(b), number(b))
                                }));

                                // Col 4: Tokens
                                let (tok_txt, tok_col) = if ks.total_tokens.reported == 0 {
                                    ("unknown".to_owned(), p.ink(p.amber))
                                } else if ks.total_tokens.missing > 0 {
                                    (
                                        format!(
                                            "{} tok (+{} unk)",
                                            desktop_fmt::compact_tokens(ks.total_tokens.sum),
                                            number(ks.total_tokens.missing)
                                        ),
                                        p.text,
                                    )
                                } else {
                                    (
                                        format!(
                                            "{} tok",
                                            desktop_fmt::compact_tokens(ks.total_tokens.sum)
                                        ),
                                        p.text,
                                    )
                                };
                                ui.label(
                                    RichText::new(tok_txt)
                                        .monospace()
                                        .size(11.5_f32)
                                        .color(tok_col),
                                )
                                .on_hover_text(format_measure(&ks.total_tokens, |n| {
                                    format!("{} tok", number(n))
                                }));

                                // Col 5: Wall-clock
                                let (ms_txt, ms_col) = if ks.elapsed_ms.reported == 0 {
                                    ("unknown".to_owned(), p.ink(p.amber))
                                } else if ks.elapsed_ms.missing > 0 {
                                    (
                                        format!(
                                            "{} (+{} unk)",
                                            format_ms_human(ks.elapsed_ms.sum),
                                            number(ks.elapsed_ms.missing)
                                        ),
                                        p.text,
                                    )
                                } else {
                                    (format_ms_human(ks.elapsed_ms.sum), p.text)
                                };
                                ui.label(
                                    RichText::new(ms_txt)
                                        .monospace()
                                        .size(11.5_f32)
                                        .color(ms_col),
                                )
                                .on_hover_text(format_measure(&ks.elapsed_ms, format_ms));

                                // Col 6: Billed USD
                                let (usd_txt, usd_col) = if ks.cost_microusd.reported == 0 {
                                    ("unknown".to_owned(), p.ink(p.amber))
                                } else if ks.cost_microusd.missing > 0 {
                                    (
                                        format!(
                                            "{} (+{} unk)",
                                            format_usd_micro(ks.cost_microusd.sum),
                                            number(ks.cost_microusd.missing)
                                        ),
                                        p.ink(p.amber),
                                    )
                                } else {
                                    (format_usd_micro(ks.cost_microusd.sum), p.text)
                                };
                                ui.label(
                                    RichText::new(usd_txt)
                                        .monospace()
                                        .size(11.5_f32)
                                        .color(usd_col),
                                )
                                .on_hover_text(if ks.cost_microusd.reported == 0 {
                                    "Provider receipts did not report per-call USD charge (unknown ≠ $0)".to_owned()
                                } else {
                                    format_measure(&ks.cost_microusd, format_usd_micro)
                                });

                                ui.end_row();
                            }
                        });
                });
        });
    design::specimen_card_chrome(
        ui.painter(),
        attr_card.response.rect,
        8.0_f32,
        None,
        p,
        dark,
    );
}

fn paint_four_tray_card(ui: &mut Ui, report: &Value, verifying: bool) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let verified_opt = report["verified_completed_inputs"].as_u64();
    let tray_measures = report["verified_tray_measures"].as_object();
    let components = report["verified_component_json_bytes"].as_object();

    const CANONICAL: [(&str, &str); 5] = [
        ("tray_1_compass", "Tray 1 · Compass"),
        ("tray_2_commission", "Tray 2 · Commission"),
        ("tray_3_chosen_pages", "Tray 3 · Chosen Pages"),
        ("tray_4_receipt", "Tray 4 · Receipt"),
        ("developer_prefix_bytes", "Developer prefix"),
    ];
    let tones = [TEAL, theme::BLUE, PURPLE, p.amber, p.muted];

    let mut row_sums: Vec<Option<u64>> = Vec::with_capacity(CANONICAL.len());
    for &(key, _) in &CANONICAL {
        let sum = tray_measures
            .and_then(|m| m.get(key))
            .and_then(|v| {
                let rep = v["reported"].as_u64().unwrap_or(0);
                v["sum"].as_u64().filter(|_| rep > 0)
            })
            .or_else(|| components.and_then(|c| c.get(key)).and_then(Value::as_u64));
        row_sums.push(sum);
    }
    let max_bytes = row_sums.iter().flatten().copied().max().unwrap_or(0);

    let comp_card = card(ui)
        .corner_radius(8)
        .stroke(Stroke::new(1.0_f32, p.border))
        .inner_margin(egui::Margin::symmetric(12, 10))
        .shadow(p.shadow())
        .show(ui, |ui| {
            ui.set_min_width((ui.available_width() - 2.0_f32).max(0.0_f32));
            section(
                ui,
                "4-Tray prompt breakdown",
                if verifying && verified_opt.is_none() {
                    "Measuring verified snapshot trays…"
                } else {
                    "Canonical Recessed Tray serialized bytes across verified calls"
                },
            );
            for (idx, ((&(key, label), &tone), &sum_opt)) in CANONICAL
                .iter()
                .zip(tones.iter())
                .zip(row_sums.iter())
                .enumerate()
            {
                if idx > 0 {
                    ui.add_space(5.0_f32);
                }
                let measure_val = tray_measures.and_then(|m| m.get(key));
                let display = if let Some(mv) = measure_val.filter(|v| {
                    v["reported"].as_u64().unwrap_or(0) > 0
                        || v["missing"].as_u64().unwrap_or(0) > 0
                }) {
                    format_measure_json(mv, |b| {
                        format!("{} ({})", human_bytes(b), counted(b, "byte", "bytes"))
                    })
                } else if let Some(b) = sum_opt {
                    format!("{} ({})", human_bytes(b), counted(b, "byte", "bytes"))
                } else if verifying && verified_opt.is_none() {
                    "Measuring…".to_owned()
                } else {
                    "unknown".to_owned()
                };
                ui.horizontal(|ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(&display)
                                .monospace()
                                .size(11.5_f32)
                                .color(if sum_opt.is_some() { p.text } else { p.muted }),
                        );
                        ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                            design::pill_tag(ui, label, tone, true, false);
                        });
                    });
                });
                let (bar, _) = ui.allocate_exact_size(
                    egui::vec2(ui.available_width().max(40.0_f32), 4.5_f32),
                    egui::Sense::hover(),
                );
                if dark {
                    ui.painter().rect_filled(bar, 2.0_f32, p.field);
                } else {
                    ui.painter().rect(
                        bar,
                        2.0_f32,
                        p.plinth,
                        Stroke::new(0.75_f32, p.border),
                        egui::StrokeKind::Inside,
                    );
                }
                if let Some(b) = sum_opt.filter(|&b| b > 0 && max_bytes > 0) {
                    let frac = (b as f64 / max_bytes as f64) as f32;
                    let fill_w = (bar.width() * frac).max(3.0_f32).min(bar.width());
                    ui.painter().rect_filled(
                        egui::Rect::from_min_size(bar.min, egui::vec2(fill_w, bar.height())),
                        2.0_f32,
                        p.ink(tone).gamma_multiply(0.84_f32),
                    );
                }
            }
        });
    design::specimen_card_chrome(
        ui.painter(),
        comp_card.response.rect,
        8.0_f32,
        None,
        p,
        dark,
    );
}

pub(super) fn activity_view(
    ui: &mut Ui,
    ctx: &ActivityViewCtx<'_>,
    state: &mut ActivityViewState<'_>,
) -> Option<String> {
    let work = ctx.work;
    let report = ctx.report;
    let report_ptr = ctx.report_ptr;
    let stats = ctx.stats;
    let verifying = ctx.verifying;
    let personas = ctx.personas;
    let sigils = ctx.sigils;
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let calls = report["calls"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let call_count = stats.call_count;

    // ONE compact, uniquely purposeful Audit Coverage & Integrity Strip
    paint_audit_integrity_strip(ui, ctx, state, calls);

    ui.add_space(10.0_f32);
    paint_four_unit_meter(ui, report, stats, verifying);

    ui.add_space(10.0_f32);
    if *state.gaps_only {
        ui.label(design::semibold("Reporting gaps", theme::SUBHEADING_TEXT).color(p.text));
        ui.small("Calls missing token counts or verified inputs. Coverage metrics above still cover the whole activity.");
        ui.add_space(6.0_f32);
        let list_data = CallListData {
            calls,
            report_ptr,
            stats,
            verifying,
            personas,
            sigils,
            gaps_only: true,
        };
        let mut list_state = CallListState {
            selected_call: state.selected_call,
            call_filter: state.call_filter,
            filter_cache: state.filter_cache,
        };
        return call_list(ui, &list_data, &mut list_state);
    }

    // Forensic sections promoted directly above the fold!
    let mut open = reasoning_receipts(ui, report, personas, sigils);
    ui.add_space(10.0_f32);

    let sources = report["text_sources"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let img_measure = &report["verified_image_bytes"];
    let img_reported = img_measure["reported"].as_u64().unwrap_or(0);
    let img_missing = img_measure["missing"].as_u64().unwrap_or(0);
    let sources_card = card(ui)
        .corner_radius(8)
        .stroke(Stroke::new(1.0_f32, p.border))
        .inner_margin(egui::Margin::symmetric(12, 10))
        .shadow(p.shadow())
        .show(ui, |ui| {
            ui.set_min_width((ui.available_width() - 2.0_f32).max(0.0_f32));
            section(
                ui,
                "Text supplied to verified calls",
                &counted(sources.len() as u64, "exact source", "exact sources"),
            );
            if sources.is_empty() {
                ui.label(
                    RichText::new(if verifying {
                        "Scanning verified sources…"
                    } else {
                        "No text resource bodies in the verified inputs."
                    })
                    .size(theme::SMALL_TEXT)
                    .color(p.muted),
                );
            } else {
                egui::ScrollArea::vertical()
                    .id_salt(("usage-verified-sources-scroll", work))
                    .max_height(240.0_f32)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        for (idx, source) in sources.iter().enumerate() {
                            if idx > 0 {
                                ui.add_space(5.0_f32);
                                design::divider_h(ui);
                                ui.add_space(5.0_f32);
                            }
                            let reference = s(source, "reference");
                            ui.horizontal(|ui| {
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if quiet_chip(ui, "Open ↗", reference) {
                                            open = Some(reference.into());
                                        }
                                        ui.with_layout(
                                            egui::Layout::left_to_right(egui::Align::Center),
                                            |ui| {
                                                if let Some(path) = source["path"].as_str() {
                                                    ui.add(
                                                        egui::Label::new(
                                                            design::semibold(path, 14.0_f32)
                                                                .color(p.text),
                                                        )
                                                        .truncate(),
                                                    )
                                                    .on_hover_ui(|ui| {
                                                        if reference.is_empty()
                                                            || reference == path
                                                        {
                                                            ui.label(path);
                                                        } else {
                                                            ui.label(format!(
                                                                "{path}\n{reference}"
                                                            ));
                                                        }
                                                    });
                                                } else {
                                                    ui.add(
                                                        egui::Label::new(
                                                            RichText::new(excerpt(reference, 44))
                                                                .monospace()
                                                                .color(p.text),
                                                        )
                                                        .truncate(),
                                                    )
                                                    .on_hover_text(reference);
                                                }
                                            },
                                        );
                                    },
                                );
                            });
                            ui.label(
                                RichText::new(format!(
                                    "{}  ·  {}  ·  {}",
                                    counted_value(
                                        &source["appearances"],
                                        "appearance",
                                        "appearances",
                                    ),
                                    counted_value(
                                        &source["text_bytes_with_repeats"],
                                        "byte supplied",
                                        "bytes supplied",
                                    ),
                                    counted_value(
                                        &source["unique_covered_bytes"],
                                        "distinct byte covered",
                                        "distinct bytes covered",
                                    ),
                                ))
                                .size(11.5_f32)
                                .color(p.muted),
                            );
                        }
                    });
            }
            if img_reported > 0 || img_missing > 0 {
                ui.add_space(6.0_f32);
                design::divider_h(ui);
                ui.add_space(4.0_f32);
                let img_label = format!(
                    "Image bytes supplied: {}",
                    format_measure_json(img_measure, |b| {
                        format!("{} ({})", human_bytes(b), counted(b, "byte", "bytes"))
                    })
                );
                ui.label(RichText::new(img_label).size(12.0_f32).color(p.muted));
            }
        });
    design::specimen_card_chrome(
        ui.painter(),
        sources_card.response.rect,
        8.0_f32,
        None,
        p,
        dark,
    );

    ui.add_space(10.0_f32);
    paint_four_tray_card(ui, report, verifying);

    if let Some(tools) = report["tool_results"].as_object().filter(|o| !o.is_empty()) {
        ui.add_space(10.0_f32);
        let tools_card = card(ui)
            .corner_radius(8)
            .stroke(Stroke::new(1.0_f32, p.border))
            .inner_margin(egui::Margin::symmetric(12, 10))
            .shadow(p.shadow())
            .show(ui, |ui| {
                ui.set_min_width((ui.available_width() - 2.0_f32).max(0.0_f32));
                egui::CollapsingHeader::new(
                    design::semibold(
                        format!("Local tool results and scans ({})", tools.len()),
                        theme::SUBHEADING_TEXT,
                    )
                    .color(p.text),
                )
                .id_salt(("usage-local-tools", work))
                .show(ui, |ui| {
                    for (idx, (tool, result)) in tools.iter().enumerate() {
                        if idx > 0 {
                            ui.add_space(5.0_f32);
                            design::divider_h(ui);
                            ui.add_space(5.0_f32);
                        }
                        ui.horizontal_wrapped(|ui| {
                            design::pill_tag(ui, tool, theme::BLUE, true, false);
                            ui.label(
                                RichText::new(counted_value(
                                    &result["results"],
                                    "result",
                                    "results",
                                ))
                                .size(theme::SMALL_TEXT)
                                .color(p.text),
                            );
                            for (key, singular, plural) in [
                                (
                                    "scanned_text_bytes",
                                    "text byte scanned",
                                    "text bytes scanned",
                                ),
                                (
                                    "scanned_revisions",
                                    "revision examined",
                                    "revisions examined",
                                ),
                                (
                                    "retrieved_bytes",
                                    "byte fetched",
                                    "bytes fetched",
                                ),
                                (
                                    "retrieved_text_bytes",
                                    "text byte browsed",
                                    "text bytes browsed",
                                ),
                                (
                                    "screenshot_bytes",
                                    "screenshot byte",
                                    "screenshot bytes",
                                ),
                                (
                                    "links_extracted",
                                    "link extracted",
                                    "links extracted",
                                ),
                                (
                                    "results_returned",
                                    "search result",
                                    "search results",
                                ),
                                (
                                    "files_searched",
                                    "file searched",
                                    "files searched",
                                ),
                                (
                                    "matches_returned",
                                    "match found",
                                    "matches found",
                                ),
                                (
                                    "entries_listed",
                                    "entry listed",
                                    "entries listed",
                                ),
                                (
                                    "output_bytes",
                                    "output byte",
                                    "output bytes",
                                ),
                                (
                                    "result_bytes",
                                    "result byte",
                                    "result bytes",
                                ),
                                (
                                    "elapsed_seconds",
                                    "second elapsed",
                                    "seconds elapsed",
                                ),
                            ] {
                                if let Some(measure) = result.get(key) {
                                    let missing = measure["missing"].as_u64().unwrap_or(0);
                                    let label = format_measure_json(measure, |n| {
                                        counted(n, singular, plural)
                                    });
                                    ui.label(
                                        RichText::new(label)
                                            .size(11.5_f32)
                                            .color(if missing > 0 {
                                                p.ink(theme::ACCENT)
                                            } else {
                                                p.muted
                                            }),
                                    );
                                }
                            }
                        });
                    }
                });
            });
        design::specimen_card_chrome(
            ui.painter(),
            tools_card.response.rect,
            8.0_f32,
            None,
            p,
            dark,
        );
    }

    ui.add_space(10.0_f32);
    design::divider_h(ui);
    ui.add_space(8.0_f32);
    section(
        ui,
        "Call receipts",
        &format!("{} recorded", number(call_count)),
    );
    if calls.is_empty() {
        card(ui)
            .corner_radius(8)
            .stroke(Stroke::new(1.0_f32, p.border))
            .inner_margin(egui::Margin::symmetric(12, 10))
            .shadow(p.shadow())
            .show(ui, |ui| {
                ui.set_min_width((ui.available_width() - 2.0_f32).max(0.0_f32));
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "No call receipts recorded yet. Model calls and their verified inputs will appear here once personas run on this activity.",
                        )
                        .color(p.muted),
                    )
                    .wrap(),
                );
            });
        open
    } else {
        let list_data = CallListData {
            calls,
            report_ptr,
            stats,
            verifying,
            personas,
            sigils,
            gaps_only: false,
        };
        let mut list_state = CallListState {
            selected_call: state.selected_call,
            call_filter: state.call_filter,
            filter_cache: state.filter_cache,
        };
        call_list(ui, &list_data, &mut list_state).or(open)
    }
}
