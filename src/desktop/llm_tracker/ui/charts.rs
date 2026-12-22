//! Signature visual instruments and charts for the LLM API Tracker Observatory & Live Vitals.

use super::{
    compact_tokens,
    fmt::{
        badge, billing_color, cache_color, clip_str, fmt_billed_or_mode, fmt_market_equiv_usd,
        fmt_tokens_with_unknown, layout_truncated, legend_dot, legend_line, persona_hue,
        persona_key, plural, show_instrument_card,
    },
    fmt_duration_ms, fmt_int, fmt_usd, fmt_usd_short,
};
use super::super::{
    pricing::BillingMode,
    store::{
        fmt_span, FlowGraph, FlowLink, FlowNode, LatencyHistogram, MetricBucket, PersonaRow,
        TrackerRollup, TrackerScope,
    },
    CallFilter, SankeyMode, TrackerController, TrackerTab,
};
use crate::desktop::{design, theme};
use eframe::egui::{
    self, pos2, vec2, Align, Align2, Color32, CornerRadius, FontId, Layout, Pos2, Rect, RichText,
    Sense, Shape, Stroke, StrokeKind, Ui,
};
use std::{collections::BTreeSet, path::PathBuf};

// ───────────────────────────── Unified Sparkline Painter ─────────────────────────────

pub(super) struct SparklineSpec {
    pub(super) primary_color: Color32,
    pub(super) fixed_max: Option<f64>,
    pub(super) rolling_capacity: usize,
}

impl SparklineSpec {
    /// Right-aligned 60-sample rolling live vitals sparkline with 50% guide hairline.
    pub(super) fn vital(primary_color: Color32, fixed_max: Option<f64>) -> Self {
        Self {
            primary_color,
            fixed_max,
            rolling_capacity: 60,
        }
    }
}

fn allocate_plinth_canvas(
    ui: &mut Ui,
    size: egui::Vec2,
    radius: u8,
    p: theme::Palette,
) -> (Rect, egui::Response) {
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    ui.painter()
        .rect_filled(rect, CornerRadius::same(radius), p.plinth);
    ui.painter().rect_stroke(
        rect,
        CornerRadius::same(radius),
        Stroke::new(0.8_f32, p.hairline),
        StrokeKind::Inside,
    );
    (rect, resp)
}

pub(super) fn paint_sparkline(
    painter: &egui::Painter,
    rect: Rect,
    values: &[f64],
    spec: SparklineSpec,
    p: theme::Palette,
) {
    painter.rect_filled(rect, CornerRadius::same(4), p.plinth);
    painter.rect_stroke(
        rect,
        CornerRadius::same(4),
        Stroke::new(0.6_f32, p.hairline.gamma_multiply(0.85)),
        StrokeKind::Inside,
    );
    let pad_x = 4.0_f32;
    let pad_y = 4.0_f32;
    let uw = (rect.width() - pad_x * 2.0).max(1.0);
    let uh = (rect.height() - pad_y * 2.0).max(1.0);
    let base_y = rect.bottom() - pad_y;

    painter.hline(
        (rect.left() + pad_x)..=(rect.right() - pad_x),
        base_y - uh * 0.5,
        Stroke::new(0.5_f32, p.hairline.gamma_multiply(0.55)),
    );

    if values.is_empty() {
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            "—",
            FontId::monospace(11.0),
            p.ink_on(p.muted, p.plinth),
        );
        return;
    }

    let obs_max = values
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v > 0.0)
        .fold(0.0_f64, f64::max);

    let y_max = spec
        .fixed_max
        .map(|fm| fm.max(obs_max))
        .unwrap_or_else(|| (obs_max * 1.15).max(1.0))
        .max(1e-6);

    let n = values.len();
    let pts: Vec<Pos2> = if n == 1 {
        let v = if values[0].is_finite() {
            values[0].max(0.0)
        } else {
            0.0
        };
        let y = base_y - ((v / y_max).clamp(0.0, 1.0) as f32) * uh;
        vec![pos2(rect.left() + pad_x, y), pos2(rect.right() - pad_x, y)]
    } else {
        let cap = (spec.rolling_capacity as f32).max(n as f32);
        let start_slot = cap - n as f32;
        let denom = (cap - 1.0).max(1.0);
        values
            .iter()
            .enumerate()
            .map(|(i, &raw)| {
                let v = if raw.is_finite() { raw.max(0.0) } else { 0.0 };
                let x = rect.left() + pad_x + ((start_slot + i as f32) / denom) * uw;
                let y = base_y - ((v / y_max).clamp(0.0, 1.0) as f32) * uh;
                pos2(x, y)
            })
            .collect()
    };

    let area_alpha = if p.dark { 0.24_f32 } else { 0.16_f32 };
    if pts.len() >= 2 {
        let fill_top = spec.primary_color.gamma_multiply(area_alpha);
        let fill_bot = spec.primary_color.gamma_multiply(0.03_f32);
        let mut mesh = egui::Mesh::default();
        for &pt in &pts {
            mesh.colored_vertex(pt, fill_top);
            mesh.colored_vertex(pos2(pt.x, base_y), fill_bot);
        }
        for i in 0u32..((pts.len() - 1) as u32) {
            let a = i * 2;
            let b = a + 1;
            let c = a + 2;
            let d = a + 3;
            mesh.add_triangle(a, b, c);
            mesh.add_triangle(b, d, c);
        }
        painter.add(mesh);
    }

    let ink = p.ink_on(spec.primary_color, p.plinth);
    let last_pt = pts.last().copied();
    painter.add(Shape::line(pts, Stroke::new(1.4_f32, ink)));
    if let Some(last) = last_pt {
        painter.circle_filled(last, 2.4_f32, ink);
    }
}

// ───────────────────────────── Optical Vernier 240° Cache Dial ─────────────────────────────

pub(super) fn paint_cache_arc_dial_instrument(
    ui: &mut Ui,
    t: &MetricBucket,
    min_h: f32,
    p: theme::Palette,
) -> f32 {
    let ratio_opt = t.cache_hit_ratio();
    let ratio = ratio_opt.unwrap_or(0.0);
    let tone = ratio_opt.map(|v| cache_color(v, p)).unwrap_or(p.muted);
    let uncached = t.input_tokens.saturating_sub(t.cached_input_tokens);
    let reuse_str = if t.cached_input_tokens > 0 && uncached > 0 {
        format!("{:.2}× input reuse", t.input_tokens as f64 / uncached as f64)
    } else if t.cached_input_tokens > 0 && uncached == 0 {
        "Full cache".to_owned()
    } else {
        "Prompt prefix reuse".to_owned()
    };

    show_instrument_card(ui, p, Some(tone), |ui| {
        ui.set_min_height(min_h);
        ui.vertical(|ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(design::caption("PROMPT CACHE VERNIER", p.muted));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    badge(ui, &reuse_str, tone, p);
                });
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
            // Optical Vernier 240° Cache-Hit Gauge (25-mark watchmaker vernier: 5 major + 20 minor ticks)
            let dial_sz = 94.0_f32;
            let (rect, resp) = ui.allocate_exact_size(vec2(dial_sz, dial_sz), Sense::hover());
            let center = pos2(rect.center().x, rect.center().y + 3.0);
            let outer_r = 44.0_f32;
            let radius = 31.0_f32;
            let start_deg = 150.0_f32; // bottom-left
            let sweep_deg = 240.0_f32; // clockwise to bottom-right

            // Recessed optical aperture well
            ui.painter().circle_filled(center, outer_r, p.plinth);
            ui.painter()
                .circle_stroke(center, outer_r, Stroke::new(0.85_f32, p.hairline));

            // 25-mark watchmaker vernier: 5 major ticks (0%, 25%, 50%, 75%, 100%) + 20 minor ticks
            let major_col = p.ink_on(p.muted, p.plinth).gamma_multiply(0.88);
            let minor_col = if p.dark {
                p.plinth.lerp_to_gamma(p.muted, 0.38)
            } else {
                p.border.lerp_to_gamma(p.muted, 0.58)
            };
            for tick in 0..=24 {
                let frac = tick as f32 / 24.0_f32;
                let deg = start_deg + sweep_deg * frac;
                let rad = deg.to_radians();
                let is_major = tick % 6 == 0;
                let r_in = if is_major { radius + 4.4 } else { radius + 7.2 };
                let r_out = if is_major { outer_r - 1.2 } else { outer_r - 2.0 };
                let lit_tick = ratio_opt.is_some() && frac <= (ratio as f32) + 0.005;
                let col = if lit_tick {
                    p.ink_on(tone, p.plinth)
                        .gamma_multiply(if is_major { 0.95 } else { 0.68 })
                } else if is_major {
                    major_col
                } else {
                    minor_col
                };
                ui.painter().line_segment(
                    [
                        pos2(center.x + r_in * rad.cos(), center.y + r_in * rad.sin()),
                        pos2(center.x + r_out * rad.cos(), center.y + r_out * rad.sin()),
                    ],
                    Stroke::new(if is_major { 1.55_f32 } else { 0.85_f32 }, col),
                );
            }

            // High-contrast dark & light background track arc
            let track_col = if p.dark {
                p.plinth.lerp_to_gamma(p.muted, 0.24)
            } else {
                p.border.lerp_to_gamma(p.muted, 0.58)
            };
            paint_arc(
                ui.painter(),
                center,
                radius,
                start_deg,
                sweep_deg,
                40,
                Stroke::new(5.5_f32, track_col),
            );

            let dial_ink = p.ink_on(tone, p.plinth);
            if ratio > 0.002 {
                paint_arc(
                    ui.painter(),
                    center,
                    radius,
                    start_deg,
                    sweep_deg * (ratio as f32).clamp(0.0, 1.0),
                    40,
                    Stroke::new(5.5_f32, tone),
                );
            }

            // Luminous pearl needle tip at the exact active hit angle
            if let Some(r_val) = ratio_opt {
                let active_deg = start_deg + sweep_deg * (r_val as f32).clamp(0.0, 1.0);
                let active_rad = active_deg.to_radians();
                let needle_tail = pos2(
                    center.x + (radius - 7.5) * active_rad.cos(),
                    center.y + (radius - 7.5) * active_rad.sin(),
                );
                let pearl_pos = pos2(
                    center.x + radius * active_rad.cos(),
                    center.y + radius * active_rad.sin(),
                );
                ui.painter().line_segment(
                    [needle_tail, pearl_pos],
                    Stroke::new(1.4_f32, dial_ink.gamma_multiply(0.9)),
                );
                ui.painter()
                    .circle_filled(pearl_pos, 4.1, p.plinth.gamma_multiply(0.9));
                ui.painter().circle_filled(pearl_pos, 3.0, dial_ink);
                ui.painter().circle_filled(
                    pos2(pearl_pos.x + 0.8, pearl_pos.y - 0.8),
                    1.1,
                    Color32::from_rgb(255, 253, 247),
                );
            }

            // Center percentage readout with guaranteed WCAG AA contrast on `p.plinth`
            let pct_txt = match ratio_opt {
                Some(r) => format!("{:.1}%", r * 100.0),
                None => "—".to_owned(),
            };
            let pct_font_size = if pct_txt.len() >= 6 { 14.5 } else { 16.5 };
            ui.painter().text(
                pos2(center.x, center.y - 3.5),
                Align2::CENTER_CENTER,
                pct_txt,
                FontId::new(pct_font_size, theme::font_mono_bold()),
                dial_ink,
            );
            ui.painter().text(
                pos2(center.x, center.y + 13.5),
                Align2::CENTER_CENTER,
                if ratio_opt.is_some() { "HIT" } else { "N/R" },
                FontId::monospace(10.5),
                p.ink_on(p.muted, p.plinth),
            );
            resp.on_hover_ui(|ui| {
                if let Some(r) = ratio_opt {
                    ui.label(format!(
                        "Prompt cache hit rate: {:.1}%\n{} cached tokens served out of {} prompt tokens across {} {}.\nGross read savings: {}\nCache write surcharge: -{}\nNet cache efficiency: {} (uncached - market)",
                        r * 100.0,
                        fmt_int(t.cached_input_tokens),
                        fmt_int(t.cache_reported_input_tokens),
                        fmt_int(t.cache_reported_calls),
                        plural(
                            t.cache_reported_calls,
                            "cache-reporting call",
                            "cache-reporting calls",
                        ),
                        fmt_usd(t.gross_cache_read_savings_usd),
                        fmt_usd(t.cache_write_surcharge_usd),
                        fmt_usd(t.net_cache_savings_usd),
                    ));
                } else {
                    ui.label("Prompt cache hit rate not reported by provider receipts in this scope.");
                }
            });

            ui.add_space(10.0);
            ui.vertical(|ui| {
                ui.add_space(2.0);
                let reused_headline =
                    format!("{} prompt tok reused", compact_tokens(t.cached_input_tokens));
                ui.add(
                    egui::Label::new(design::semibold(&reused_headline, 15.0_f32).color(p.text))
                        .truncate(),
                )
                .on_hover_text(format!(
                    "{} cached prompt tokens reused out of {} cache-reported prompt tokens",
                    fmt_int(t.cached_input_tokens),
                    fmt_int(t.cache_reported_input_tokens),
                ));

                // Qualify hypothetical commercial cache value explicitly with `~`
                let net = t.net_cache_savings_usd;
                let net_tone = if net > 1e-6 {
                    p.green
                } else if net < -1e-6 {
                    p.amber
                } else {
                    p.muted
                };
                let cache_val_str = if net > 1e-6 {
                    format!("~{} est. API cache value", fmt_usd(net))
                } else if net < -1e-6 {
                    format!("~{} est. API cache surcharge", fmt_usd(net))
                } else {
                    "No est. API cache delta".to_owned()
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(&cache_val_str)
                            .monospace()
                            .size(11.0)
                            .color(p.ink_on(net_tone, p.panel)),
                    )
                    .truncate(),
                )
                .on_hover_text(&cache_val_str);

                // Token-proportion reuse bar matching the vernier dial %
                // (Cached prompt [green] / Cache write [amber] / Fresh prompt [teal])
                let prompt_denom = if t.cache_reported_input_tokens > 0 {
                    t.cache_reported_input_tokens
                } else {
                    t.input_tokens
                };
                let cached_tok = t.cached_input_tokens.min(prompt_denom);
                let write_tok = t
                    .cache_write_tokens
                    .min(prompt_denom.saturating_sub(cached_tok));
                let fresh_tok = prompt_denom.saturating_sub(cached_tok.saturating_add(write_tok));

                ui.add_space(5.0);
                let ew = ui.available_width().max(72.0);
                let (erect, eresp) = ui.allocate_exact_size(vec2(ew, 8.0), Sense::hover());
                ui.painter()
                    .rect_filled(erect, CornerRadius::same(4), p.plinth);
                if prompt_denom > 0 {
                    let mut x = erect.left();
                    let c_w = (erect.width()
                        * (cached_tok as f64 / prompt_denom as f64) as f32)
                        .min(erect.width());
                    if c_w >= 1.5 {
                        ui.painter().rect_filled(
                            Rect::from_min_size(pos2(x, erect.top()), vec2(c_w, erect.height())),
                            CornerRadius::same(3),
                            p.green,
                        );
                        x = (x + c_w + 1.0).min(erect.right());
                    }
                    let w_w = (erect.width()
                        * (write_tok as f64 / prompt_denom as f64) as f32)
                        .min((erect.right() - x).max(0.0));
                    if w_w >= 1.5 {
                        ui.painter().rect_filled(
                            Rect::from_min_size(pos2(x, erect.top()), vec2(w_w, erect.height())),
                            CornerRadius::same(2),
                            p.amber,
                        );
                        x = (x + w_w + 1.0).min(erect.right());
                    }
                    let f_w = (erect.right() - x).max(0.0);
                    if fresh_tok > 0 && f_w >= 1.5 {
                        ui.painter().rect_filled(
                            Rect::from_min_size(pos2(x, erect.top()), vec2(f_w, erect.height())),
                            CornerRadius::same(3),
                            p.teal.gamma_multiply(if p.dark { 0.45 } else { 0.62 }),
                        );
                    }
                }
                eresp.on_hover_ui(|ui| {
                    if prompt_denom > 0 {
                        let pct = (cached_tok as f64 / prompt_denom as f64) * 100.0;
                        ui.label(format!(
                            "Prompt token reuse: {pct:.1}%\nCached: {} · Fresh: {}{}\nEst. API cache value: ~{} (uncached ~{} → net ~{})",
                            fmt_int(cached_tok),
                            fmt_int(fresh_tok),
                            if write_tok > 0 {
                                format!(" · Write: {}", fmt_int(write_tok))
                            } else {
                                String::new()
                            },
                            fmt_usd(net),
                            fmt_usd(t.uncached_equiv_usd),
                            fmt_usd(t.market_equiv_usd),
                        ));
                    } else {
                        ui.label("No prompt token breakdown recorded in this scope.");
                    }
                });

                ui.add_space(4.0);
                let gross = t.gross_cache_read_savings_usd.max(0.0);
                let surcharge = t.cache_write_surcharge_usd.max(0.0);
                let has_surcharge = surcharge > 1e-9;
                if has_surcharge && (gross + surcharge) > 1e-6 {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!(
                                "Est. read +~{} · write -~{}",
                                fmt_usd_short(gross),
                                fmt_usd_short(surcharge),
                            ))
                            .monospace()
                            .size(10.5)
                            .color(p.muted),
                        )
                        .truncate(),
                    );
                } else if prompt_denom > 0 {
                    let sub_short = format!(
                        "{} / {} prompt · {} fresh",
                        compact_tokens(cached_tok),
                        compact_tokens(prompt_denom),
                        compact_tokens(fresh_tok),
                    );
                    let sub_full = format!(
                        "{} cached / {} prompt · {} fresh",
                        fmt_int(cached_tok),
                        fmt_int(prompt_denom),
                        fmt_int(fresh_tok),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(sub_short)
                                .monospace()
                                .size(10.5)
                                .color(p.muted),
                        )
                        .truncate()
                        .show_tooltip_when_elided(false),
                    )
                    .on_hover_text(sub_full);
                } else if t.wasted_rejected_tokens > 0 {
                    ui.label(
                        RichText::new(format!(
                            "Retries: {} (~{})",
                            compact_tokens(t.wasted_rejected_tokens),
                            fmt_usd(t.wasted_rejected_market_usd)
                        ))
                        .size(11.0)
                        .color(p.ink_on(p.coral, p.panel)),
                    );
                } else {
                    ui.label(
                        RichText::new("Zero schema-retry waste")
                            .size(11.0)
                            .color(p.muted),
                    );
                }
            });
        });
        })
        .response
        .rect
        .height()
    })
    .inner
}

fn paint_arc(
    painter: &egui::Painter,
    center: Pos2,
    radius: f32,
    start_deg: f32,
    sweep_deg: f32,
    steps: usize,
    stroke: Stroke,
) {
    let n = steps.max(4);
    let mut pts = Vec::with_capacity(n + 1);
    for i in 0..=n {
        let deg = start_deg + sweep_deg * (i as f32 / n as f32);
        let rad = deg.to_radians();
        pts.push(pos2(
            center.x + radius * rad.cos(),
            center.y + radius * rad.sin(),
        ));
    }
    painter.add(Shape::line(pts, stroke));
}

// ───────────────────────────── SIGNATURE VISUAL #2: Sankey Flow Ribbon ─────────────────────────────

pub(super) fn show_sankey_flow_ribbon_card(
    ui: &mut Ui,
    ctrl: &mut TrackerController,
    flow_by_purpose: &FlowGraph,
    flow_by_persona: &FlowGraph,
    p: theme::Palette,
) {
    show_instrument_card(ui, p, Some(p.accent), |ui| {
        let by_persona = ctrl.sankey_mode == SankeyMode::ByPersona;
        let flow = if by_persona {
            flow_by_persona
        } else {
            flow_by_purpose
        };
        let valid_triples: BTreeSet<(usize, usize, usize)> = flow
            .triples
            .iter()
            .copied()
            .filter(|&(ai, mi, pi)| {
                ai < flow.accounts.len() && mi < flow.models.len() && pi < flow.purposes.len()
            })
            .collect();
        let edge_count = flow.acct_to_model.len() + flow.model_to_purpose.len();
        let active_paths = if !valid_triples.is_empty() {
            valid_triples.len()
        } else {
            flow.acct_to_model.len().max(flow.model_to_purpose.len())
        };

        ui.horizontal_wrapped(|ui| {
            ui.label(design::semibold("Attribution Flow", 15.0_f32).color(p.text));
            ui.label(
                RichText::new(if by_persona {
                    "Account → Model → Persona"
                } else {
                    "Account → Model → Purpose"
                })
                .size(11.5)
                .color(p.muted),
            );
            if active_paths > 0 {
                let col3_lbl = if by_persona {
                    plural(flow.purposes.len() as u64, "persona", "personas")
                } else {
                    plural(flow.purposes.len() as u64, "purpose", "purposes")
                };
                badge(
                    ui,
                    &format!(
                        "{active_paths} {}",
                        plural(active_paths as u64, "path", "paths")
                    ),
                    p.accent,
                    p,
                )
                .on_hover_text(format!(
                    "{} {} → {} {} → {} {col3_lbl}\n{} end-to-end {} ({} ribbon {})",
                    flow.accounts.len(),
                    plural(flow.accounts.len() as u64, "account", "accounts"),
                    flow.models.len(),
                    plural(flow.models.len() as u64, "model", "models"),
                    flow.purposes.len(),
                    active_paths,
                    plural(active_paths as u64, "path", "paths"),
                    edge_count,
                    plural(edge_count as u64, "edge", "edges"),
                ));
            }
            egui::Frame::new()
                .fill(if p.dark { p.plinth } else { p.header })
                .stroke(Stroke::new(0.85_f32, p.hairline))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(egui::Margin::same(2))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        for (mode, lbl) in [
                            (SankeyMode::ByPurpose, "By Purpose"),
                            (SankeyMode::ByPersona, "By Persona"),
                        ] {
                            let active = ctrl.sankey_mode == mode;
                            let fill = if active {
                                p.wash(p.accent)
                            } else {
                                Color32::TRANSPARENT
                            };
                            let stroke = if active {
                                Stroke::new(0.85_f32, p.border_for(p.accent))
                            } else {
                                Stroke::NONE
                            };
                            let ink = if active {
                                p.ink_on(p.accent, fill)
                            } else {
                                p.muted
                            };
                            if ui
                                .add(
                                    egui::Button::new(design::medium(lbl, 11.0_f32).color(ink))
                                        .fill(fill)
                                        .stroke(stroke)
                                        .corner_radius(CornerRadius::same(4))
                                        .min_size(vec2(0.0, 19.0)),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                                && !active
                            {
                                ctrl.sankey_mode = mode;
                            }
                        }
                    });
                });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(if by_persona {
                        "Hover any node to trace path · Click Account or Persona to filter"
                    } else {
                        "Hover any node to trace path · Click Account or Purpose to filter"
                    })
                    .size(11.0)
                    .color(p.muted),
                );
            });
        });
        ui.add_space(8.0);

        if flow.accounts.is_empty() || flow.models.is_empty() || flow.purposes.is_empty() {
            ui.label(
                RichText::new("No API flow recorded in this scope and time window yet.")
                    .size(12.0)
                    .color(p.muted),
            );
            return;
        }

        let max_nodes = flow
            .accounts
            .len()
            .max(flow.models.len())
            .max(flow.purposes.len())
            .clamp(1, 6);
        let node_h = 42.0_f32;
        let node_gap = 7.0_f32;
        let top_header_h = 18.0_f32;
        let canvas_h = top_header_h + (max_nodes as f32) * (node_h + node_gap) + 6.0;
        let avail_w = ui.available_width();
        let canvas_w = avail_w.max(600.0);

        let mut hovered_acct: Option<usize> = None;
        let mut hovered_mod: Option<usize> = None;
        let mut hovered_purp: Option<usize> = None;
        let mut hovered_link: Option<(bool, usize)> = None;
        let mut clicked_account: Option<String> = None;
        let mut clicked_task: Option<(PathBuf, String)> = None;
        let mut clicked_persona: Option<String> = None;

        egui::ScrollArea::horizontal()
            .id_salt("llm-tracker-sankey-scroll")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                let (rect, canvas_resp) =
                    allocate_plinth_canvas(ui, vec2(canvas_w, canvas_h), 8, p);

                let pad_x = 12.0_f32;
                let inner_w = (rect.width() - pad_x * 2.0).max(200.0);
                let col_w = (inner_w * 0.275).clamp(155.0, 290.0);
                let gap_w = ((inner_w - col_w * 3.0) * 0.5).max(28.0);

                let x_acct = rect.left() + pad_x;
                let x_mod = x_acct + col_w + gap_w;
                let x_purp = x_mod + col_w + gap_w;

                // Column micro-headers
                let hdr_y = rect.top() + 10.0;
                for (x, title) in [
                    (x_acct, "ACCOUNTS & BILLING"),
                    (x_mod, "MODELS"),
                    (
                        x_purp,
                        if by_persona {
                            "PERSONAS (WHEN ACTIVE)"
                        } else {
                            "PURPOSES / TASKS (WHEN USED)"
                        },
                    ),
                ] {
                    ui.painter().text(
                        pos2(x + 4.0, hdr_y),
                        Align2::LEFT_CENTER,
                        title,
                        FontId::monospace(11.0),
                        p.ink_on(p.muted, p.plinth),
                    );
                }

                let body_top = rect.top() + top_header_h + 4.0;
                let body_h = (rect.bottom() - body_top - 6.0).max(node_h);

                let layout_col = |nodes: &[FlowNode], col_x: f32| -> Vec<Rect> {
                    let n = nodes.len();
                    let total_h = (n as f32) * node_h + ((n.saturating_sub(1)) as f32) * node_gap;
                    let start_y = body_top + ((body_h - total_h) * 0.5).max(0.0);
                    (0..n)
                        .map(|i| {
                            let y = start_y + (i as f32) * (node_h + node_gap);
                            Rect::from_min_size(pos2(col_x, y), vec2(col_w, node_h))
                        })
                        .collect()
                };

                let acct_rects = layout_col(&flow.accounts, x_acct);
                let mod_rects = layout_col(&flow.models, x_mod);
                let purp_rects = layout_col(&flow.purposes, x_purp);

                // Precompute thicknesses, proportional edge ports, and Bézier curves once for both hit-testing and painting.
                let max_link_tok = flow
                    .acct_to_model
                    .iter()
                    .chain(flow.model_to_purpose.iter())
                    .map(|l| l.tokens)
                    .max()
                    .unwrap_or(1)
                    .max(1) as f64;
                let link_thickness = |l: &FlowLink| -> f32 {
                    if l.tokens == 0 {
                        1.8_f32
                    } else {
                        (((l.tokens as f64 / max_link_tok).sqrt()) * 14.0).clamp(2.5, 15.0) as f32
                    }
                };
                let am_thicks: Vec<f32> = flow.acct_to_model.iter().map(link_thickness).collect();
                let mp_thicks: Vec<f32> =
                    flow.model_to_purpose.iter().map(link_thickness).collect();

                let am_ports = compute_link_port_ys(
                    &flow.acct_to_model,
                    &am_thicks,
                    &acct_rects,
                    &mod_rects,
                );
                let mp_ports = compute_link_port_ys(
                    &flow.model_to_purpose,
                    &mp_thicks,
                    &mod_rects,
                    &purp_rects,
                );

                let am_curves: Vec<Vec<Pos2>> = flow
                    .acct_to_model
                    .iter()
                    .enumerate()
                    .map(|(i, l)| {
                        let (y0, y1) = am_ports[i];
                        bezier_points(
                            pos2(acct_rects[l.from_idx].right(), y0),
                            pos2(mod_rects[l.to_idx].left(), y1),
                        )
                    })
                    .collect();
                let mp_curves: Vec<Vec<Pos2>> = flow
                    .model_to_purpose
                    .iter()
                    .enumerate()
                    .map(|(i, l)| {
                        let (y0, y1) = mp_ports[i];
                        bezier_points(
                            pos2(mod_rects[l.from_idx].right(), y0),
                            pos2(purp_rects[l.to_idx].left(), y1),
                        )
                    })
                    .collect();

                // Detect node hover first, then direct ribbon hover!
                let pointer = ui.ctx().pointer_hover_pos();
                hovered_acct =
                    pointer.and_then(|pos| acct_rects.iter().position(|r| r.contains(pos)));
                hovered_mod =
                    pointer.and_then(|pos| mod_rects.iter().position(|r| r.contains(pos)));
                hovered_purp =
                    pointer.and_then(|pos| purp_rects.iter().position(|r| r.contains(pos)));

                if hovered_acct.is_none() && hovered_mod.is_none() && hovered_purp.is_none() {
                    if let Some(pos) = pointer.filter(|p| rect.contains(*p)) {
                        let mut best: Option<(bool, usize, f32)> = None;
                        for (i, pts) in am_curves.iter().enumerate() {
                            let hit_r = (am_thicks[i] * 0.5 + 2.0).max(6.0);
                            let d = point_to_polyline_dist(pos, pts);
                            if d <= hit_r && best.is_none_or(|(_, _, bd)| d < bd) {
                                best = Some((true, i, d));
                            }
                        }
                        for (i, pts) in mp_curves.iter().enumerate() {
                            let hit_r = (mp_thicks[i] * 0.5 + 2.0).max(6.0);
                            let d = point_to_polyline_dist(pos, pts);
                            if d <= hit_r && best.is_none_or(|(_, _, bd)| d < bd) {
                                best = Some((false, i, d));
                            }
                        }
                        hovered_link = best.map(|(is_am, idx, _)| (is_am, idx));
                    }
                }

                let any_hover = hovered_acct.is_some()
                    || hovered_mod.is_some()
                    || hovered_purp.is_some()
                    || hovered_link.is_some();

                // Compute exact connected nodes & links using observed `(account, model, purpose)` triples!
                let mut lit_accts = vec![false; flow.accounts.len()];
                let mut lit_mods = vec![false; flow.models.len()];
                let mut lit_purps = vec![false; flow.purposes.len()];
                let mut lit_am = vec![false; flow.acct_to_model.len()];
                let mut lit_mp = vec![false; flow.model_to_purpose.len()];

                if let Some(ai) = hovered_acct {
                    lit_accts[ai] = true;
                    for (li, l) in flow.acct_to_model.iter().enumerate() {
                        if l.from_idx == ai {
                            lit_am[li] = true;
                            lit_mods[l.to_idx] = true;
                        }
                    }
                    for &(tai, tmi, tpi) in &flow.triples {
                        if tai == ai {
                            lit_mods[tmi] = true;
                            lit_purps[tpi] = true;
                        }
                    }
                    for (li, l) in flow.model_to_purpose.iter().enumerate() {
                        if flow
                            .triples
                            .iter()
                            .any(|&(tai, tmi, tpi)| tai == ai && tmi == l.from_idx && tpi == l.to_idx)
                        {
                            lit_mp[li] = true;
                        }
                    }
                } else if let Some(mi) = hovered_mod {
                    lit_mods[mi] = true;
                    for (li, l) in flow.acct_to_model.iter().enumerate() {
                        if l.to_idx == mi {
                            lit_am[li] = true;
                            lit_accts[l.from_idx] = true;
                        }
                    }
                    for (li, l) in flow.model_to_purpose.iter().enumerate() {
                        if l.from_idx == mi {
                            lit_mp[li] = true;
                            lit_purps[l.to_idx] = true;
                        }
                    }
                } else if let Some(pi) = hovered_purp {
                    lit_purps[pi] = true;
                    for (li, l) in flow.model_to_purpose.iter().enumerate() {
                        if l.to_idx == pi {
                            lit_mp[li] = true;
                            lit_mods[l.from_idx] = true;
                        }
                    }
                    for &(tai, tmi, tpi) in &flow.triples {
                        if tpi == pi {
                            lit_accts[tai] = true;
                            lit_mods[tmi] = true;
                        }
                    }
                    for (li, l) in flow.acct_to_model.iter().enumerate() {
                        if flow
                            .triples
                            .iter()
                            .any(|&(tai, tmi, tpi)| tpi == pi && tai == l.from_idx && tmi == l.to_idx)
                        {
                            lit_am[li] = true;
                        }
                    }
                } else if let Some((is_am, li)) = hovered_link {
                    if is_am {
                        let l = &flow.acct_to_model[li];
                        lit_am[li] = true;
                        lit_accts[l.from_idx] = true;
                        lit_mods[l.to_idx] = true;
                        for &(tai, tmi, tpi) in &flow.triples {
                            if tai == l.from_idx && tmi == l.to_idx {
                                lit_purps[tpi] = true;
                            }
                        }
                        for (mli, ml) in flow.model_to_purpose.iter().enumerate() {
                            if flow.triples.iter().any(|&(tai, tmi, tpi)| {
                                tai == l.from_idx
                                    && tmi == l.to_idx
                                    && ml.from_idx == tmi
                                    && ml.to_idx == tpi
                            }) {
                                lit_mp[mli] = true;
                            }
                        }
                    } else {
                        let l = &flow.model_to_purpose[li];
                        lit_mp[li] = true;
                        lit_mods[l.from_idx] = true;
                        lit_purps[l.to_idx] = true;
                        for &(tai, tmi, tpi) in &flow.triples {
                            if tmi == l.from_idx && tpi == l.to_idx {
                                lit_accts[tai] = true;
                            }
                        }
                        for (ali, al) in flow.acct_to_model.iter().enumerate() {
                            if flow.triples.iter().any(|&(tai, tmi, tpi)| {
                                tmi == l.from_idx
                                    && tpi == l.to_idx
                                    && al.from_idx == tai
                                    && al.to_idx == tmi
                            }) {
                                lit_am[ali] = true;
                            }
                        }
                    }
                }

                // Pass 1: paint all solid Bézier ribbons and dashed coral failure polylines,
                // collecting failure pill placements per column gap so Pass 2 draws them on top of ALL ribbons.
                let mut am_fail_pills: Vec<(Pos2, u64, bool)> = Vec::new();
                let mut mp_fail_pills: Vec<(Pos2, u64, bool)> = Vec::new();
                let paint_links = |links: &[FlowLink],
                                   from_nodes: &[FlowNode],
                                   curves: &[Vec<Pos2>],
                                   thicks: &[f32],
                                   lit_links: &[bool],
                                   fail_pills: &mut Vec<(Pos2, u64, bool)>| {
                    for (i, l) in links.iter().enumerate() {
                        let lit = !any_hover || lit_links[i];
                        let pts = &curves[i];
                        if l.tokens == 0 && l.failed_calls > 0 {
                            if let Some(mid) =
                                paint_failed_dashed_polyline(ui.painter(), pts, lit, p)
                            {
                                fail_pills.push((mid, l.failed_calls, lit));
                            }
                            continue;
                        }
                        if l.tokens == 0 {
                            let col = p.muted.gamma_multiply(if lit { 0.55 } else { 0.16 });
                            ui.painter().extend(Shape::dashed_line(
                                pts,
                                Stroke::new(1.2_f32, col),
                                4.0_f32,
                                4.0_f32,
                            ));
                            continue;
                        }
                        let mode = from_nodes[l.from_idx]
                            .billing_mode
                            .unwrap_or(BillingMode::PayPerToken);
                        let base_col = billing_color(mode, p);
                        let ribbon_col = if p.dark {
                            base_col
                        } else {
                            p.ink_on(base_col, p.plinth)
                        };
                        let cache_col = if p.dark {
                            p.green
                        } else {
                            p.ink_on(p.green, p.plinth)
                        };
                        let cache_denom = if l.cache_reported_input_tokens > 0 {
                            l.cache_reported_input_tokens
                        } else {
                            l.input_tokens
                        };
                        let cache_frac = if l.cache_reported_input_tokens > 0 && cache_denom > 0 {
                            (l.cached_tokens as f32 / cache_denom as f32).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        paint_bezier_ribbon(
                            ui.painter(),
                            pts,
                            RibbonStyle {
                                thickness: thicks[i],
                                color: ribbon_col,
                                cache_color: cache_col,
                                cache_frac,
                                lit,
                                dark: p.dark,
                            },
                        );
                        if l.failed_calls > 0 {
                            let dy = (thicks[i] * 0.5 + 3.0_f32).min(11.0_f32);
                            let fail_pts: Vec<Pos2> =
                                pts.iter().map(|pt| pos2(pt.x, pt.y + dy)).collect();
                            if let Some(mid) =
                                paint_failed_dashed_polyline(ui.painter(), &fail_pts, lit, p)
                            {
                                fail_pills.push((mid, l.failed_calls, lit));
                            }
                        }
                    }
                };
                paint_links(
                    &flow.acct_to_model,
                    &flow.accounts,
                    &am_curves,
                    &am_thicks,
                    &lit_am,
                    &mut am_fail_pills,
                );
                paint_links(
                    &flow.model_to_purpose,
                    &flow.models,
                    &mp_curves,
                    &mp_thicks,
                    &lit_mp,
                    &mut mp_fail_pills,
                );
                // Pass 2: draw all failure pills with opaque `p.plinth` fills above EVERY ribbon,
                // sorted by `y` and nudged >= 16px apart per column gap.
                let pill_y_bounds = (body_top + 8.0, (rect.bottom() - 10.0).max(body_top + 8.0));
                paint_failed_link_pills(ui.painter(), am_fail_pills, pill_y_bounds, p);
                paint_failed_link_pills(ui.painter(), mp_fail_pills, pill_y_bounds, p);

                // Direct ribbon hover tooltip
                if let Some((is_am, li)) = hovered_link {
                    let (from_title, to_title, link) = if is_am {
                        let l = &flow.acct_to_model[li];
                        (
                            flow.accounts[l.from_idx].title.as_str(),
                            flow.models[l.to_idx].title.as_str(),
                            l,
                        )
                    } else {
                        let l = &flow.model_to_purpose[li];
                        (
                            flow.models[l.from_idx].title.as_str(),
                            flow.purposes[l.to_idx].title.as_str(),
                            l,
                        )
                    };
                    canvas_resp.on_hover_ui(|ui| {
                        ui.label(
                            design::semibold(format!("{from_title} → {to_title}"), 12.0_f32)
                                .color(p.text),
                        );
                        if link.tokens == 0 && link.failed_calls > 0 {
                            ui.label(
                                RichText::new(format!(
                                    "{} failed {} · 0 tokens",
                                    fmt_int(link.failed_calls),
                                    if link.failed_calls == 1 { "call" } else { "calls" }
                                ))
                                .monospace()
                                .size(11.0)
                                .color(p.ink_on(p.coral, p.panel)),
                            );
                        } else {
                            let cache_note = if link.cache_reported_input_tokens > 0 {
                                let pct = (link.cached_tokens as f64
                                    / link.cache_reported_input_tokens as f64)
                                    * 100.0;
                                format!(
                                    " · {} cached ({pct:.1}%)",
                                    compact_tokens(link.cached_tokens)
                                )
                            } else {
                                String::new()
                            };
                            let fail_note = if link.failed_calls > 0 {
                                format!(" · {} failed", link.failed_calls)
                            } else {
                                String::new()
                            };
                            ui.label(
                                RichText::new(format!(
                                    "{} {} · {} tok{cache_note}{fail_note}",
                                    fmt_int(link.calls),
                                    plural(link.calls, "call", "calls"),
                                    compact_tokens(link.tokens),
                                ))
                                .monospace()
                                .size(11.0)
                                .color(p.muted),
                            );
                        }
                    });
                }

                // Paint interactive node cards across all 3 columns
                for (i, node) in flow.accounts.iter().enumerate() {
                    let r = acct_rects[i];
                    let lit = !any_hover || lit_accts[i];
                    let tone = node
                        .billing_mode
                        .map(|m| billing_color(m, p))
                        .unwrap_or(p.accent);
                    let active_filter = ctrl.filter_account.as_deref() == Some(node.id.as_str());
                    let resp = paint_flow_node(
                        ui,
                        ("flow-acct", i),
                        r,
                        node,
                        FlowNodeStyle {
                            tone,
                            lit,
                            selected: active_filter,
                            clickable: true,
                        },
                        p,
                    );
                    if resp.clicked() {
                        clicked_account = Some(node.id.clone());
                    }
                }

                for (i, node) in flow.models.iter().enumerate() {
                    let r = mod_rects[i];
                    let lit = !any_hover || lit_mods[i];
                    let tone = node
                        .billing_mode
                        .map(|m| billing_color(m, p))
                        .unwrap_or(p.teal);
                    let _ = paint_flow_node(
                        ui,
                        ("flow-mod", i),
                        r,
                        node,
                        FlowNodeStyle {
                            tone,
                            lit,
                            selected: false,
                            clickable: false,
                        },
                        p,
                    );
                }

                for (i, node) in flow.purposes.iter().enumerate() {
                    let r = purp_rects[i];
                    let lit = !any_hover || lit_purps[i];
                    let tone = if node.quota_blocked {
                        p.coral
                    } else if by_persona {
                        persona_hue(node.actor_key.as_deref().unwrap_or(&node.title))
                    } else {
                        p.accent
                    };
                    let resp = paint_flow_node(
                        ui,
                        ("flow-purp", i),
                        r,
                        node,
                        FlowNodeStyle {
                            tone,
                            lit,
                            selected: false,
                            clickable: true,
                        },
                        p,
                    );
                    if resp.clicked() {
                        if by_persona {
                            clicked_persona = Some(
                                node.actor_label
                                    .clone()
                                    .unwrap_or_else(|| node.title.clone()),
                            );
                        } else if let (Some(ws), Some(wid)) = (&node.workspace_dir, &node.work_id) {
                            clicked_task = Some((ws.clone(), wid.clone()));
                        }
                    }
                }
            });

        let any_hover = hovered_acct.is_some()
            || hovered_mod.is_some()
            || hovered_purp.is_some()
            || hovered_link.is_some();

        // Plain-English live hover callout bar right underneath the Sankey canvas!
        ui.add_space(6.0);
        let fmt_cache_share = |node: &FlowNode| -> String {
            let denom = if node.cache_reported_input_tokens > 0 {
                node.cache_reported_input_tokens
            } else {
                node.input_tokens
            };
            if node.cache_reported_input_tokens > 0 && denom > 0 && node.cached_tokens > 0 {
                format!(
                    " ({:.0}% cached)",
                    (node.cached_tokens as f64 / denom as f64) * 100.0
                )
            } else {
                String::new()
            }
        };
        let story = if let Some(ai) = hovered_acct {
            let a = &flow.accounts[ai];
            format!(
                "ACCOUNT: {} ({})  ·  Used {}  ·  {} {}  ·  {} tok{}  ·  Actual {} / Market {}  ·  Click to filter",
                a.title,
                a.subtitle,
                a.span_label,
                fmt_int(a.calls),
                plural(a.calls, "call", "calls"),
                fmt_tokens_with_unknown(a.tokens, a.unreported_token_calls),
                fmt_cache_share(a),
                fmt_billed_or_mode(a.actual_usd, a.unreported_cost_calls, a.billing_mode),
                fmt_market_equiv_usd(a.market_usd, a.tokens, a.unreported_token_calls),
            )
        } else if let Some(mi) = hovered_mod {
            let m = &flow.models[mi];
            format!(
                "MODEL: {} ({})  ·  Used {}  ·  {} {}  ·  {} tok{}  ·  Actual {} / Market {}",
                m.title,
                m.subtitle,
                m.span_label,
                fmt_int(m.calls),
                plural(m.calls, "call", "calls"),
                fmt_tokens_with_unknown(m.tokens, m.unreported_token_calls),
                fmt_cache_share(m),
                fmt_billed_or_mode(m.actual_usd, m.unreported_cost_calls, m.billing_mode),
                fmt_market_equiv_usd(m.market_usd, m.tokens, m.unreported_token_calls),
            )
        } else if let Some(pi) = hovered_purp {
            let t = &flow.purposes[pi];
            if by_persona {
                format!(
                    "PERSONA: {} ({})  ·  Active: {}  ·  {} {}  ·  {} tok{}  ·  Est. API equiv. {}  ·  Click to filter Calls",
                    clip_str(&t.title, 48),
                    t.subtitle,
                    t.span_label,
                    fmt_int(t.calls),
                    plural(t.calls, "call", "calls"),
                    fmt_tokens_with_unknown(t.tokens, t.unreported_token_calls),
                    fmt_cache_share(t),
                    fmt_market_equiv_usd(t.market_usd, t.tokens, t.unreported_token_calls),
                )
            } else {
                format!(
                    "PURPOSE: \"{}\" ({})  ·  When: {}  ·  {} {}  ·  {} tok{}  ·  Est. API equiv. {}  ·  Click to open task scope",
                    clip_str(&t.title, 48),
                    t.subtitle,
                    t.span_label,
                    fmt_int(t.calls),
                    plural(t.calls, "call", "calls"),
                    fmt_tokens_with_unknown(t.tokens, t.unreported_token_calls),
                    fmt_cache_share(t),
                    fmt_market_equiv_usd(t.market_usd, t.tokens, t.unreported_token_calls),
                )
            }
        } else if let Some((is_am, li)) = hovered_link {
            let (from_t, to_t, l) = if is_am {
                let l = &flow.acct_to_model[li];
                (
                    flow.accounts[l.from_idx].title.as_str(),
                    flow.models[l.to_idx].title.as_str(),
                    l,
                )
            } else {
                let l = &flow.model_to_purpose[li];
                (
                    flow.models[l.from_idx].title.as_str(),
                    flow.purposes[l.to_idx].title.as_str(),
                    l,
                )
            };
            if l.tokens == 0 && l.failed_calls > 0 {
                format!(
                    "FAILED PATH: {} → {}  ·  {} failed {} (0 tokens)",
                    clip_str(from_t, 32),
                    clip_str(to_t, 40),
                    fmt_int(l.failed_calls),
                    plural(l.failed_calls, "call", "calls"),
                )
            } else {
                let cache_note = if l.cache_reported_input_tokens > 0 && l.cached_tokens > 0 {
                    format!(
                        " ({:.0}% cached)",
                        (l.cached_tokens as f64 / l.cache_reported_input_tokens as f64) * 100.0
                    )
                } else {
                    String::new()
                };
                format!(
                    "PATH: {} → {}  ·  {} {}  ·  {} tok{}",
                    clip_str(from_t, 32),
                    clip_str(to_t, 40),
                    fmt_int(l.calls),
                    plural(l.calls, "call", "calls"),
                    compact_tokens(l.tokens),
                    cache_note,
                )
            }
        } else {
            let acct_n = flow.accounts.len();
            let mod_n = flow.models.len();
            let purp_n = flow.purposes.len();
            let col3_lbl = if by_persona {
                plural(purp_n as u64, "persona", "personas")
            } else {
                plural(purp_n as u64, "purpose", "purposes")
            };
            format!(
                "Ribbon width = tokens · Green inner core = prompt cache reuse · Dashed coral = failed · {} {} → {} {} → {} {col3_lbl} ({} {})",
                acct_n,
                plural(acct_n as u64, "account", "accounts"),
                mod_n,
                plural(mod_n as u64, "model", "models"),
                purp_n,
                active_paths,
                plural(active_paths as u64, "active path", "active paths"),
            )
        };
        ui.label(
            RichText::new(story)
                .monospace()
                .size(11.0)
                .color(if any_hover { p.text } else { p.muted }),
        );

        if let Some(ak) = clicked_account {
            if ctrl.filter_account.as_deref() == Some(ak.as_str()) {
                ctrl.filter_account = None;
            } else {
                ctrl.filter_account = Some(ak);
            }
            ctrl.recompute();
        }
        if let Some((ws, wid)) = clicked_task {
            ctrl.scope = TrackerScope::Task {
                workspace: ws,
                work_id: wid,
            };
            ctrl.recompute();
        }
        if let Some(label) = clicked_persona {
            ctrl.call_search = label;
            ctrl.call_filter = CallFilter::All;
            ctrl.tab = TrackerTab::Calls;
            ui.ctx().request_repaint();
        }
    });
}

fn bezier_points(p0: Pos2, p3: Pos2) -> Vec<Pos2> {
    let dx = (p3.x - p0.x) * 0.48;
    let p1 = pos2(p0.x + dx, p0.y);
    let p2 = pos2(p3.x - dx, p3.y);
    let steps = 22usize;
    let mut pts = Vec::with_capacity(steps + 1);
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let omt = 1.0 - t;
        let x = omt * omt * omt * p0.x
            + 3.0 * omt * omt * t * p1.x
            + 3.0 * omt * t * t * p2.x
            + t * t * t * p3.x;
        let y = omt * omt * omt * p0.y
            + 3.0 * omt * omt * t * p1.y
            + 3.0 * omt * t * t * p2.y
            + t * t * t * p3.y;
        pts.push(pos2(x, y));
    }
    pts
}

fn point_to_polyline_dist(pt: Pos2, poly: &[Pos2]) -> f32 {
    let mut best = f32::INFINITY;
    for seg in poly.windows(2) {
        let a = seg[0];
        let b = seg[1];
        let ab = b - a;
        let len_sq = ab.x * ab.x + ab.y * ab.y;
        let t = if len_sq > 1e-6 {
            (((pt.x - a.x) * ab.x + (pt.y - a.y) * ab.y) / len_sq).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let proj = pos2(a.x + ab.x * t, a.y + ab.y * t);
        let d = pt.distance(proj);
        if d < best {
            best = d;
        }
    }
    best
}

fn assign_edge_ports(
    rect: Rect,
    ordered_links: &[usize],
    thicknesses: &[f32],
    out: &mut [f32],
) {
    if ordered_links.is_empty() {
        return;
    }
    if ordered_links.len() == 1 {
        out[ordered_links[0]] = rect.center().y;
        return;
    }
    let avail_h = (rect.height() - 10.0).max(4.0);
    let gap = 1.5_f32;
    let total_gap = gap * (ordered_links.len() - 1) as f32;
    let sum_t: f32 = ordered_links.iter().map(|&li| thicknesses[li]).sum();
    let scale = if sum_t + total_gap > avail_h {
        (avail_h - total_gap).max(2.0) / sum_t.max(1.0)
    } else {
        1.0
    };
    let used_h = sum_t * scale + total_gap;
    let mut y = rect.center().y - used_h * 0.5;
    for &li in ordered_links {
        let band = thicknesses[li] * scale;
        out[li] = y + band * 0.5;
        y += band + gap;
    }
}

fn compute_link_port_ys(
    links: &[FlowLink],
    thicknesses: &[f32],
    from_rects: &[Rect],
    to_rects: &[Rect],
) -> Vec<(f32, f32)> {
    let mut from_ys = vec![0.0_f32; links.len()];
    let mut to_ys = vec![0.0_f32; links.len()];

    let mut out_buckets: Vec<Vec<usize>> = vec![Vec::new(); from_rects.len()];
    let mut in_buckets: Vec<Vec<usize>> = vec![Vec::new(); to_rects.len()];
    for (i, l) in links.iter().enumerate() {
        if l.from_idx < out_buckets.len() {
            out_buckets[l.from_idx].push(i);
        }
        if l.to_idx < in_buckets.len() {
            in_buckets[l.to_idx].push(i);
        }
    }
    for (ni, bucket) in out_buckets.iter_mut().enumerate() {
        bucket.sort_by_key(|&li| links[li].to_idx);
        assign_edge_ports(from_rects[ni], bucket, thicknesses, &mut from_ys);
    }
    for (ni, bucket) in in_buckets.iter_mut().enumerate() {
        bucket.sort_by_key(|&li| links[li].from_idx);
        assign_edge_ports(to_rects[ni], bucket, thicknesses, &mut to_ys);
    }
    from_ys.into_iter().zip(to_ys).collect()
}

fn paint_failed_dashed_polyline(
    painter: &egui::Painter,
    center_pts: &[Pos2],
    lit: bool,
    p: theme::Palette,
) -> Option<Pos2> {
    let col = p.coral.gamma_multiply(if lit { 0.90 } else { 0.22 });
    painter.extend(Shape::dashed_line(
        center_pts,
        Stroke::new(if lit { 1.5_f32 } else { 1.0_f32 }, col),
        5.0_f32,
        4.0_f32,
    ));
    center_pts.get(center_pts.len() / 2).copied()
}

fn paint_failed_link_pills(
    painter: &egui::Painter,
    mut pills: Vec<(Pos2, u64, bool)>,
    y_bounds: (f32, f32),
    p: theme::Palette,
) {
    if pills.is_empty() {
        return;
    }
    pills.sort_by(|a, b| a.0.y.total_cmp(&b.0.y));
    let (y_min, y_max) = y_bounds;
    let min_sep = 18.5_f32;
    let mut ys: Vec<f32> = pills
        .iter()
        .map(|(pos, _, _)| pos.y.clamp(y_min, y_max))
        .collect();
    for i in 1..ys.len() {
        if ys[i] - ys[i - 1] < min_sep {
            ys[i] = ys[i - 1] + min_sep;
        }
    }
    if let Some(&last) = ys.last() {
        if last > y_max {
            let shift = last - y_max;
            for y in &mut ys {
                *y = (*y - shift).max(y_min);
            }
            for i in (1..ys.len()).rev() {
                if ys[i] - ys[i - 1] < min_sep {
                    ys[i - 1] = (ys[i] - min_sep).max(y_min);
                }
            }
        }
    }
    for pass_lit in [false, true] {
        for (&(mid, failed_calls, lit), &y) in pills.iter().zip(&ys) {
            if lit != pass_lit {
                continue;
            }
            let center = pos2(mid.x, y);
            let col = p.coral.gamma_multiply(if lit { 0.90 } else { 0.22 });
            let lbl = format!("{failed_calls} failed");
            let font = FontId::monospace(10.0);
            let ink = p
                .ink_on(p.coral, p.plinth)
                .gamma_multiply(if lit { 0.95 } else { 0.35 });
            let galley = painter.layout_no_wrap(lbl, font, ink);
            let pad = vec2(5.0, 1.5);
            let pill_r = Rect::from_center_size(center, galley.size() + pad * 2.0);
            painter.rect_filled(pill_r, CornerRadius::same(4), p.plinth);
            painter.rect_stroke(
                pill_r,
                CornerRadius::same(4),
                Stroke::new(0.85_f32, col.gamma_multiply(if lit { 0.85 } else { 0.75 })),
                StrokeKind::Inside,
            );
            painter.galley(
                pos2(
                    pill_r.center().x - galley.size().x * 0.5,
                    pill_r.center().y - galley.size().y * 0.5,
                ),
                galley,
                ink,
            );
        }
    }
}

struct RibbonStyle {
    thickness: f32,
    color: Color32,
    cache_color: Color32,
    cache_frac: f32,
    lit: bool,
    dark: bool,
}

fn paint_bezier_ribbon(painter: &egui::Painter, center_pts: &[Pos2], style: RibbonStyle) {
    let alpha = if style.lit {
        if style.dark { 0.34 } else { 0.52 }
    } else if style.dark {
        0.07
    } else {
        0.06
    };
    painter.add(Shape::line(
        center_pts.to_vec(),
        Stroke::new(style.thickness, style.color.gamma_multiply(alpha)),
    ));
    // Explicit crisp inner `p.green` stroke for prompt cache reuse core!
    if style.cache_frac > 0.01 {
        let core_w = (style.thickness * style.cache_frac * 0.55)
            .clamp(1.6_f32, (style.thickness - 1.5_f32).max(1.6_f32));
        let core_alpha = if style.lit { 0.92 } else { 0.18 };
        painter.add(Shape::line(
            center_pts.to_vec(),
            Stroke::new(core_w, style.cache_color.gamma_multiply(core_alpha)),
        ));
    } else {
        let spine_alpha = if style.lit {
            if style.dark { 0.55 } else { 0.72 }
        } else {
            0.12
        };
        painter.add(Shape::line(
            center_pts.to_vec(),
            Stroke::new(
                if style.lit { 1.1_f32 } else { 0.8_f32 },
                style.color.gamma_multiply(spine_alpha),
            ),
        ));
    }
}

struct FlowNodeStyle {
    tone: Color32,
    lit: bool,
    selected: bool,
    clickable: bool,
}

fn paint_flow_node(
    ui: &mut Ui,
    id_salt: (&str, usize),
    rect: Rect,
    node: &FlowNode,
    style: FlowNodeStyle,
    p: theme::Palette,
) -> egui::Response {
    let tone = style.tone;
    let lit = style.lit;
    let selected = style.selected;
    let clickable = style.clickable;
    let sense = if clickable {
        Sense::click()
    } else {
        Sense::hover()
    };
    let resp = ui.interact(rect, ui.id().with(id_salt), sense);
    let hovered = resp.hovered();

    let fill = if selected {
        p.panel
            .lerp_to_gamma(tone, if p.dark { 0.26 } else { 0.16 })
    } else if hovered {
        p.hover
    } else {
        p.panel
    };
    let chrome_alpha = if lit { 1.0 } else { 0.55 };
    let chrome_tone = if p.dark { tone } else { p.ink_on(tone, fill) };
    let border_col = if selected || hovered {
        chrome_tone
    } else if node.quota_blocked {
        p.coral.gamma_multiply(0.75)
    } else {
        p.border
    };

    ui.painter().rect(
        rect,
        CornerRadius::same(7),
        fill,
        Stroke::new(
            if selected || hovered { 1.25_f32 } else { 0.85_f32 },
            border_col.gamma_multiply(chrome_alpha),
        ),
        StrokeKind::Inside,
    );
    // Left accent spine
    ui.painter().rect_filled(
        Rect::from_min_max(
            pos2(rect.left() + 1.0, rect.top() + 5.0),
            pos2(rect.left() + 4.0, rect.bottom() - 5.0),
        ),
        CornerRadius::same(2),
        chrome_tone.gamma_multiply(chrome_alpha),
    );

    let inner_x = rect.left() + 10.0;
    let title_font = FontId::proportional(12.0);
    let title_max_w = (rect.right() - 8.0 - inner_x).max(20.0);
    let title_col = if lit {
        p.ink_on(p.text, fill)
    } else {
        p.ink_on(p.muted, fill)
    };
    let title_galley = layout_truncated(ui, &node.title, title_font, title_col, title_max_w);
    ui.painter().galley(
        pos2(inner_x, rect.top() + 12.5 - title_galley.size().y * 0.5),
        title_galley,
        title_col,
    );

    // Measure `right_stat` width BEFORE painting `span_label` so they never collide!
    let right_stat = format!(
        "{} · {}",
        fmt_tokens_with_unknown(node.tokens, node.unreported_token_calls),
        fmt_market_equiv_usd(node.market_usd, node.tokens, node.unreported_token_calls),
    );
    let right_font = FontId::monospace(11.0);
    let right_col = p.ink_on(tone, fill);
    let right_galley = ui
        .painter()
        .layout_no_wrap(right_stat, right_font, right_col);
    let right_w = right_galley.size().x;
    let right_x = (rect.right() - 8.0 - right_w).max(inner_x + 4.0);
    ui.painter().galley(
        pos2(right_x, rect.bottom() - 11.5 - right_galley.size().y * 0.5),
        right_galley,
        right_col,
    );

    let left_avail = (right_x - 8.0 - inner_x).max(0.0);
    if left_avail >= 24.0 && !node.span_label.is_empty() {
        let sub_font = FontId::monospace(11.0);
        let sub_col = if lit {
            p.ink_on(p.muted, fill)
        } else {
            p.ink_on(p.muted_subtle(), fill)
        };
        let sub_galley = layout_truncated(ui, &node.span_label, sub_font, sub_col, left_avail);
        ui.painter().galley(
            pos2(inner_x, rect.bottom() - 11.5 - sub_galley.size().y * 0.5),
            sub_galley,
            sub_col,
        );
    }

    if clickable {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        resp
    }
}

// ───────────────────────────── SIGNATURE VISUAL #3: Per-Persona Cost & Efficiency Constellation ─────────────────────────────

fn nice_two_step_max(raw: f64) -> f64 {
    if !raw.is_finite() || raw <= 1e-6 {
        return 0.010;
    }
    let target_half = (raw * 1.12) * 0.5;
    let exp = target_half.log10().floor();
    let base = 10.0_f64.powf(exp);
    let norm = target_half / base;
    let nice_norm = if norm <= 1.0 {
        1.0
    } else if norm <= 1.5 {
        1.5
    } else if norm <= 2.0 {
        2.0
    } else if norm <= 2.5 {
        2.5
    } else if norm <= 3.0 {
        3.0
    } else if norm <= 4.0 {
        4.0
    } else if norm <= 5.0 {
        5.0
    } else if norm <= 7.5 {
        7.5
    } else {
        10.0
    };
    (nice_norm * base) * 2.0
}

fn fmt_y_cost_tick(val: f64, y_max: f64) -> String {
    if y_max >= 10.0 {
        format!("${val:.1}")
    } else if y_max >= 1.0 {
        format!("${val:.2}")
    } else {
        format!("${val:.3}")
    }
}

pub(super) fn show_persona_constellation_card(
    ui: &mut Ui,
    ctrl: &mut TrackerController,
    personas: &[PersonaRow],
    p: theme::Palette,
) {
    show_instrument_card(ui, p, Some(p.purple), |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                design::semibold("Persona Cost & Efficiency Constellation", 15.0_f32).color(p.text),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new("Size = tokens · Click sigil to filter Calls")
                        .size(11.0)
                        .color(p.muted),
                );
            });
        });
        ui.add_space(6.0);

        let plot_w = ui.available_width().max(220.0);
        let (rect, _) = allocate_plinth_canvas(ui, vec2(plot_w, 208.0_f32), 7, p);

        let pad_l = 60.0_f32;
        let pad_r = 16.0_f32;
        let pad_t = 22.0_f32;
        let pad_b = 52.0_f32;
        let inner = Rect::from_min_max(
            pos2(rect.left() + pad_l, rect.top() + pad_t),
            pos2(
                (rect.right() - pad_r).max(rect.left() + pad_l + 40.0),
                (rect.bottom() - pad_b).max(rect.top() + pad_t + 40.0),
            ),
        );
        let mid_x = inner.center().x;
        let mid_y = inner.center().y;

        // Y-axis title above the left tick column
        ui.painter().text(
            pos2(rect.left() + 8.0, rect.top() + 11.0),
            Align2::LEFT_CENTER,
            "MARKET $/CALL",
            FontId::monospace(10.0),
            p.ink_on(p.muted, p.plinth),
        );

        // Subtle quadrant washes & cues: bottom-right = "LEAN & CACHED", top-left = "COLD / HEAVY"
        let fast_rect = Rect::from_min_max(pos2(mid_x, mid_y), inner.max);
        let cold_rect = Rect::from_min_max(inner.min, pos2(mid_x, mid_y));
        ui.painter().rect_filled(
            fast_rect,
            CornerRadius::same(3),
            p.green.gamma_multiply(if p.dark { 0.08 } else { 0.06 }),
        );
        ui.painter().rect_filled(
            cold_rect,
            CornerRadius::same(3),
            p.amber.gamma_multiply(if p.dark { 0.08 } else { 0.06 }),
        );
        ui.painter().text(
            pos2(inner.right() - 6.0, inner.bottom() - 9.0),
            Align2::RIGHT_CENTER,
            "LEAN & CACHED",
            FontId::monospace(11.0),
            p.ink_on(p.green, p.plinth),
        );
        ui.painter().text(
            pos2(inner.left() + 6.0, inner.top() + 9.0),
            Align2::LEFT_CENTER,
            "COLD / HEAVY",
            FontId::monospace(11.0),
            p.ink_on(p.amber, p.plinth),
        );

        // Recompute settled Constellation layout ONLY when rollup generation or inner size changes.
        // Stored as offsets relative to `inner.min` so scrolling, hovering, and idle frames skip
        // the 28-iteration spring overlap-separation pass completely.
        let size_bits = [inner.width().to_bits(), inner.height().to_bits()];
        if ctrl.constellation_cache.rollup_seq != ctrl.rollup_seq
            || ctrl.constellation_cache.persona_count != personas.len()
            || ctrl.constellation_cache.size_bits != size_bits
        {
            let mut max_cost_per_call = 0.0_f64;
            let mut max_tokens = 1_u64;
            for per in personas {
                let calls = per.metrics.calls.max(1) as f64;
                let cpc = per.metrics.market_equiv_usd / calls;
                if cpc.is_finite() && cpc > max_cost_per_call {
                    max_cost_per_call = cpc;
                }
                max_tokens = max_tokens.max(per.metrics.total_tokens);
            }
            let y_max = nice_two_step_max(max_cost_per_call);
            let w = inner.width();
            let h = inner.height();

            let shown = personas.len().min(24);
            let mut settled: Vec<(usize, egui::Vec2, egui::Vec2, f32, Color32, Option<f64>, f64)> =
                personas
                    .iter()
                    .take(shown)
                    .enumerate()
                    .map(|(idx, per)| {
                        let cache_opt = per.metrics.cache_hit_ratio();
                        let x_frac = cache_opt.unwrap_or(0.0).clamp(0.0, 1.0) as f32;
                        let calls = per.metrics.calls.max(1) as f64;
                        let cpc = (per.metrics.market_equiv_usd / calls).max(0.0);
                        let y_frac = (cpc / y_max).clamp(0.0, 1.0) as f32;
                        let r = (8.0
                            + ((per.metrics.total_tokens as f64 / max_tokens as f64).sqrt() as f32)
                                * 9.0)
                            .clamp(8.0, 17.0);
                        let cx = (w * x_frac).clamp(r, (w - r).max(r));
                        let cy = (h * (1.0 - y_frac)).clamp(r, (h - r).max(r));
                        let off = vec2(cx, cy);
                        let col = persona_hue(persona_key(&per.actor, &per.actor_label));
                        (idx, off, off, r, col, cache_opt, cpc)
                    })
                    .collect();

            for iter in 0..28usize {
                let mut moved = false;
                for a in 0..settled.len() {
                    for b in (a + 1)..settled.len() {
                        let pa = settled[a].1;
                        let pb = settled[b].1;
                        let ra = settled[a].3;
                        let rb = settled[b].3;
                        let min_dist = ra + rb + 3.0_f32;
                        let mut delta = pb - pa;
                        let mut dist = delta.length();
                        if dist < min_dist {
                            if dist < 1e-3 {
                                // Bias spread gently to the right & vertically when pinned against the left 0% axis.
                                let pinned_left = pa.x <= ra + 2.0_f32;
                                let angle = if pinned_left {
                                    let step = ((a + b + iter) % 5) as f32;
                                    -1.1_f32 + step * 0.55_f32
                                } else {
                                    ((a * 7 + b * 13 + iter) as f32) * 2.399_963_2_f32
                                };
                                delta = vec2(angle.cos(), angle.sin());
                                dist = 1.0_f32;
                            }
                            let push = (min_dist - dist) * 0.52_f32;
                            let dir = delta / dist;
                            let next_a = pa - dir * push;
                            let next_b = pb + dir * push;
                            settled[a].1 = vec2(
                                next_a.x.clamp(ra, (w - ra).max(ra)),
                                next_a.y.clamp(ra, (h - ra).max(ra)),
                            );
                            settled[b].1 = vec2(
                                next_b.x.clamp(rb, (w - rb).max(rb)),
                                next_b.y.clamp(rb, (h - rb).max(rb)),
                            );
                            moved = true;
                        }
                    }
                }
                if !moved {
                    break;
                }
            }

            ctrl.constellation_cache.rollup_seq = ctrl.rollup_seq;
            ctrl.constellation_cache.persona_count = personas.len();
            ctrl.constellation_cache.size_bits = size_bits;
            ctrl.constellation_cache.y_max = y_max;
            ctrl.constellation_cache.nodes = settled;
        }
        let y_max = ctrl.constellation_cache.y_max;

        // Gridlines & axis ticks
        let grid_col = p.hairline.gamma_multiply(0.8);
        for frac in [0.0_f32, 0.25, 0.5, 0.75, 1.0] {
            let x = inner.left() + inner.width() * frac;
            if frac > 0.0 && frac < 1.0 {
                ui.painter().vline(
                    x,
                    inner.y_range(),
                    Stroke::new(
                        if (frac - 0.5).abs() < 0.01 { 0.9_f32 } else { 0.55_f32 },
                        grid_col,
                    ),
                );
            }
            if frac == 0.0 || frac == 0.5 || frac == 1.0 {
                ui.painter().line_segment(
                    [pos2(x, inner.bottom()), pos2(x, inner.bottom() + 3.0)],
                    Stroke::new(0.8_f32, p.border.gamma_multiply(0.75)),
                );
                let align = if frac == 0.0 {
                    Align2::LEFT_CENTER
                } else if frac == 1.0 {
                    Align2::RIGHT_CENTER
                } else {
                    Align2::CENTER_CENTER
                };
                ui.painter().text(
                    pos2(x, inner.bottom() + 11.0),
                    align,
                    format!("{:.0}%", frac * 100.0),
                    FontId::monospace(11.0),
                    p.ink_on(p.muted, p.plinth),
                );
            }
        }
        for frac in [0.0_f32, 0.5, 1.0] {
            let y = inner.bottom() - inner.height() * frac;
            if frac > 0.0 && frac < 1.0 {
                ui.painter()
                    .hline(inner.x_range(), y, Stroke::new(0.85_f32, grid_col));
            }
            let val = y_max * (frac as f64);
            ui.painter().text(
                pos2(inner.left() - 6.0, y),
                Align2::RIGHT_CENTER,
                fmt_y_cost_tick(val, y_max),
                FontId::monospace(11.0),
                p.ink_on(p.muted, p.plinth),
            );
        }
        ui.painter().text(
            pos2(inner.center().x, inner.bottom() + 27.0),
            Align2::CENTER_CENTER,
            "CACHE HIT %",
            FontId::monospace(11.0),
            p.ink_on(p.muted, p.plinth),
        );
        ui.painter().rect_stroke(
            inner,
            CornerRadius::same(2),
            Stroke::new(0.7_f32, p.border.gamma_multiply(0.6)),
            StrokeKind::Inside,
        );

        let mut clicked_persona: Option<String> = None;
        let pointer = ui.ctx().pointer_hover_pos();
        let nodes = &ctrl.constellation_cache.nodes;

        let hovered_idx = pointer.and_then(|pos| {
            let mut best: Option<(usize, f32)> = None;
            for &(idx, settled_off, _, r, _, _, _) in nodes {
                let c = inner.min + settled_off;
                let d = c.distance(pos);
                if d <= r + 4.0 && best.is_none_or(|(_, bd)| d < bd) {
                    best = Some((idx, d));
                }
            }
            best.map(|(i, _)| i)
        });

        // Paint subtle origin tethers for nudged sigils so exact plotted coordinates stay transparent.
        for &(idx, settled_off, orig_off, r, col, _, _) in nodes {
            let c = inner.min + settled_off;
            let orig = inner.min + orig_off;
            if c.distance(orig) > 6.0_f32 {
                let is_hov = hovered_idx == Some(idx);
                let tether_col = p
                    .ink_on(col, p.plinth)
                    .gamma_multiply(if is_hov { 0.65_f32 } else { 0.30_f32 });
                let dir = (orig - c).normalized();
                let start = c + dir * (r + 1.0_f32);
                ui.painter()
                    .line_segment([start, orig], Stroke::new(0.8_f32, tether_col));
                ui.painter().circle_filled(orig, 1.8_f32, tether_col);
            }
        }

        // Paint non-hovered persona sigil crystals first, then hovered node on top
        let draw_order = nodes
            .iter()
            .filter(|n| hovered_idx != Some(n.0))
            .chain(nodes.iter().filter(|n| hovered_idx == Some(n.0)));

        for &(idx, settled_off, _, r, col, cache_opt, cpc) in draw_order {
            let c = inner.min + settled_off;
            let per = &personas[idx];
            let is_hov = hovered_idx == Some(idx);
            let ink = p.ink_on(col, p.plinth);
            let sigil_sz = r * 2.0;
            let sigil_rect = Rect::from_center_size(c, vec2(sigil_sz, sigil_sz));
            let sigil_cr =
                CornerRadius::same((sigil_sz * 0.22_f32).round().clamp(3.0, 10.0) as u8);

            if is_hov {
                // Precision crosshair guides to X & Y axes
                ui.painter().line_segment(
                    [pos2(inner.left(), c.y), pos2(sigil_rect.left() - 2.0, c.y)],
                    Stroke::new(0.85_f32, ink.gamma_multiply(0.65)),
                );
                ui.painter().line_segment(
                    [pos2(c.x, sigil_rect.bottom() + 2.0), pos2(c.x, inner.bottom())],
                    Stroke::new(0.85_f32, ink.gamma_multiply(0.65)),
                );
                ui.painter().rect_stroke(
                    sigil_rect.expand(2.5),
                    CornerRadius::same(
                        (sigil_sz * 0.22_f32 + 2.0).round().clamp(4.0, 12.0) as u8,
                    ),
                    Stroke::new(1.35_f32, ink),
                    StrokeKind::Outside,
                );
            }

            let pid = persona_key(&per.actor, &per.actor_label);
            let spec = design::PersonaSigilSpec::seeded(pid);
            design::persona_sigil(ui, sigil_rect, &per.actor_label, col, &spec);

            if hovered_idx.is_some() && !is_hov {
                ui.painter()
                    .rect_filled(sigil_rect, sigil_cr, p.plinth.gamma_multiply(0.42));
            }

            let hit_rect = Rect::from_center_size(c, vec2((r + 3.0) * 2.0, (r + 3.0) * 2.0));
            let resp = ui
                .interact(
                    hit_rect,
                    ui.id().with(("persona-star", idx, &per.actor)),
                    Sense::click(),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_ui(|ui| {
                    let net_cache_str = if (per.metrics.unreported_token_calls > 0
                        || per.metrics.unreported_cost_calls > 0)
                        && per.metrics.cache_reported_calls == 0
                    {
                        "unknown".to_owned()
                    } else if per.metrics.cache_reported_calls == 0 {
                        "—".to_owned()
                    } else if per.metrics.unreported_token_calls > 0 {
                        format!(
                            "{} (+{} unknown)",
                            fmt_usd(per.metrics.net_cache_savings_usd),
                            per.metrics.unreported_token_calls,
                        )
                    } else {
                        fmt_usd(per.metrics.net_cache_savings_usd)
                    };
                    ui.label(format!(
                        "{} ({})\nModel: {} · Account: {}\nCalls: {} · Tokens: {}\nCache hit: {} · Cost/call: {}\nTotal market equiv: {} · Net cache: {net_cache_str}\n\nClick to filter Calls tab to this persona",
                        per.actor_label,
                        per.workspace_name,
                        per.primary_model,
                        per.account_display,
                        fmt_int(per.metrics.calls),
                        fmt_tokens_with_unknown(
                            per.metrics.total_tokens,
                            per.metrics.unreported_token_calls,
                        ),
                        cache_opt
                            .map(|v| format!("{:.1}%", v * 100.0))
                            .unwrap_or_else(|| "Not reported".to_owned()),
                        fmt_market_equiv_usd(
                            cpc,
                            per.metrics.total_tokens,
                            per.metrics.unreported_token_calls,
                        ),
                        fmt_market_equiv_usd(
                            per.metrics.market_equiv_usd,
                            per.metrics.total_tokens,
                            per.metrics.unreported_token_calls,
                        ),
                    ));
                });
            if resp.clicked() {
                clicked_persona = Some(per.actor_label.clone());
            }
        }

        // Deterministic greedy 2D label collision pass (below, above, right, left, NE, NW, SE, SW)
        // staying inside `inner`, drawing a delicate 1px hairline leader if shifted > 6px from bubble edge.
        let label_font = FontId::proportional(11.0);
        let bounds = inner.shrink(2.0);
        let clamp_rect_to = |r_in: Rect| -> Rect {
            let w = r_in.width();
            let h = r_in.height();
            let max_x = (bounds.right() - w).max(bounds.left());
            let max_y = (bounds.bottom() - h).max(bounds.top());
            let x = r_in.left().clamp(bounds.left(), max_x);
            let y = r_in.top().clamp(bounds.top(), max_y);
            Rect::from_min_size(pos2(x, y), vec2(w, h))
        };
        let dist_to_rect = |pt: Pos2, r_box: Rect| -> f32 {
            let nx = pt.x.clamp(r_box.left(), r_box.right());
            let ny = pt.y.clamp(r_box.top(), r_box.bottom());
            pt.distance(pos2(nx, ny))
        };

        let mut placed_rects: Vec<Rect> = Vec::new();
        for &(idx, settled_off, _, r, col, _, _) in nodes {
            let c = inner.min + settled_off;
            let is_hov = hovered_idx == Some(idx);
            if !(is_hov || (hovered_idx.is_none() && idx < 4)) {
                continue;
            }
            let per = &personas[idx];
            let ink = p.ink_on(col, p.plinth);
            let text_col = if is_hov { p.ink_on(p.text, p.plinth) } else { ink };
            let lbl = clip_str(&per.actor_label, 14);
            let galley = ui
                .painter()
                .layout_no_wrap(lbl, label_font.clone(), text_col);
            let sz = galley.size();
            let tw = sz.x;
            let th = sz.y;

            let mut best_rect = clamp_rect_to(Rect::from_center_size(
                pos2(c.x, c.y + r + 4.0 + th * 0.5),
                sz,
            ));
            let mut best_score = (usize::MAX, usize::MAX, usize::MAX, usize::MAX, usize::MAX);

            'search: for ring in 0..3usize {
                let d = r + 4.0 + (ring as f32) * (th + 7.0);
                let diag = d * 0.72;
                let candidates = [
                    // Below
                    Rect::from_center_size(pos2(c.x, c.y + d + th * 0.5), sz),
                    // Above
                    Rect::from_center_size(pos2(c.x, c.y - d - th * 0.5), sz),
                    // Right
                    Rect::from_center_size(pos2(c.x + d + tw * 0.5, c.y), sz),
                    // Left
                    Rect::from_center_size(pos2(c.x - d - tw * 0.5, c.y), sz),
                    // NE
                    Rect::from_min_size(pos2(c.x + diag, c.y - diag - th), sz),
                    // NW
                    Rect::from_min_size(pos2(c.x - diag - tw, c.y - diag - th), sz),
                    // SE
                    Rect::from_min_size(pos2(c.x + diag, c.y + diag), sz),
                    // SW
                    Rect::from_min_size(pos2(c.x - diag - tw, c.y + diag), sz),
                ];
                for (dir_idx, raw_r) in candidates.into_iter().enumerate() {
                    let cand = clamp_rect_to(raw_r);
                    let label_hits = placed_rects
                        .iter()
                        .filter(|pr| cand.intersects(pr.expand(2.0)))
                        .count();
                    let own_hit = usize::from(dist_to_rect(c, cand) < r + 1.0);
                    let other_hits = nodes
                        .iter()
                        .filter(|&&(o_idx, o_off, _, or, _, _, _)| {
                            o_idx != idx && dist_to_rect(inner.min + o_off, cand) < or + 1.0
                        })
                        .count();
                    let score = (label_hits, own_hit, other_hits, ring, dir_idx);
                    if score < best_score {
                        best_score = score;
                        best_rect = cand;
                        if label_hits == 0 && own_hit == 0 && other_hits == 0 {
                            break 'search;
                        }
                    }
                }
            }

            let nearest = pos2(
                c.x.clamp(best_rect.left(), best_rect.right()),
                c.y.clamp(best_rect.top(), best_rect.bottom()),
            );
            let center_dist = c.distance(nearest);
            if center_dist - r > 6.0 && center_dist > 1e-3 {
                let dir = (nearest - c) / center_dist;
                let start = c + dir * (r + 1.5);
                let end = nearest - dir * 1.5;
                if start.distance(end) > 2.0 {
                    ui.painter().line_segment(
                        [start, end],
                        Stroke::new(1.0_f32, ink.gamma_multiply(0.48)),
                    );
                }
            }

            ui.painter().galley(best_rect.min, galley, text_col);
            placed_rects.push(best_rect);
        }

        if let Some(actor_lbl) = clicked_persona {
            ctrl.call_search = actor_lbl;
            ctrl.call_filter = CallFilter::All;
            ctrl.tab = TrackerTab::Calls;
            ui.ctx().request_repaint();
        }
    });
}

// ───────────────────────────── SIGNATURE VISUAL #4: Latency & Decode-Speed Histogram ─────────────────────────────

pub(super) fn show_latency_histogram_card(
    ui: &mut Ui,
    hist: &LatencyHistogram,
    p: theme::Palette,
) {
    show_instrument_card(ui, p, Some(p.teal), |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(
                design::semibold("Latency & Decode-Speed Distribution", 15.0_f32).color(p.text),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                badge(ui, &format!("P99 {}", fmt_duration_ms(hist.p99_ms)), p.coral, p);
                badge(ui, &format!("P90 {}", fmt_duration_ms(hist.p90_ms)), p.amber, p);
                badge(ui, &format!("P50 {}", fmt_duration_ms(hist.p50_ms)), p.teal, p);
            });
        });
        ui.add_space(6.0);

        let has_decode = hist.decode_sample_count > 0 && !hist.decode_bins.is_empty();
        let chart_w = ui.available_width().max(200.0);
        let chart_h = if has_decode { 128.0_f32 } else { 208.0_f32 };
        let (rect, _) = allocate_plinth_canvas(ui, vec2(chart_w, chart_h), 7, p);

        let pad_l = 28.0_f32;
        let pad_r = 12.0_f32;
        let pad_bot = 26.0_f32;
        let usable_w = (rect.width() - pad_l - pad_r).max(20.0);

        // Piecewise logarithmic x-scale matching the 6 clean log-spaced buckets
        // (`<1s`, `1–3s`, `3–10s`, `10–30s`, `30–90s`, `90s+`), with general
        // `ln(1 + ms) / ln(1 + max_ms)` fallback so extreme outliers never compress P50/P90/P99.
        let is_log6 = hist.bins.len() == 6
            && hist.bins[0].0 == 0
            && hist.bins[0].1 == 1_000
            && hist.bins[4].1 == 90_000;
        let log_x_frac = |ms: u64| -> f32 {
            if is_log6 {
                const EDGES: [u64; 6] = [0, 1_000, 3_000, 10_000, 30_000, 90_000];
                let top_hi = hist.max_ms.max(180_000);
                for b in 0..6usize {
                    let lo = EDGES[b];
                    let hi = if b < 5 { EDGES[b + 1] } else { top_hi };
                    if ms <= hi || b == 5 {
                        let lo_l = (1.0 + lo as f64).ln();
                        let hi_l = (1.0 + hi.max(lo + 1) as f64).ln();
                        let v_l = (1.0 + ms.clamp(lo, hi) as f64).ln();
                        let inner_f = ((v_l - lo_l) / (hi_l - lo_l).max(1e-9)).clamp(0.0, 1.0);
                        return ((b as f64 + inner_f) / 6.0).clamp(0.0, 1.0) as f32;
                    }
                }
            }
            let denom = (1.0 + hist.max_ms.max(1) as f64).ln().max(1e-9);
            (((1.0 + ms as f64).ln()) / denom).clamp(0.0, 1.0) as f32
        };

        // Merge truly coincident P50/P90/P99 markers (< 3px apart) so we never draw
        // duplicate smeared dashed lines; otherwise detect pill collisions and gently repel
        // horizontally or stagger vertically onto distinct non-overlapping tiers with leader lines.
        struct RefMarkerGroup {
            label: String,
            x: f32,
            lx: f32,
            half_w: f32,
            col: Color32,
            tier: usize,
        }
        let marker_font = FontId::monospace(10.0);
        let pill_pad_x = 4.0_f32;
        let pill_h = 13.5_f32;
        let raw_markers = [
            ("P50", rect.left() + pad_l + usable_w * log_x_frac(hist.p50_ms), p.teal),
            ("P90", rect.left() + pad_l + usable_w * log_x_frac(hist.p90_ms), p.amber),
            ("P99", rect.left() + pad_l + usable_w * log_x_frac(hist.p99_ms), p.coral),
        ];
        let mut ref_groups: Vec<RefMarkerGroup> = Vec::with_capacity(3);
        for (lbl, x, col) in raw_markers {
            if let Some(prev) = ref_groups.last_mut() {
                if (x - prev.x).abs() < 3.0_f32 {
                    prev.label.push('/');
                    prev.label.push_str(lbl);
                    prev.x = (prev.x + x) * 0.5_f32;
                    prev.col = col;
                    continue;
                }
            }
            ref_groups.push(RefMarkerGroup {
                label: lbl.to_owned(),
                x,
                lx: x,
                half_w: 14.0_f32,
                col,
                tier: 0,
            });
        }
        let min_lbl_left = rect.left() + pad_l;
        let max_lbl_right = rect.right() - pad_r;
        let lbl_gap = 6.0_f32;
        for g in &mut ref_groups {
            let text_w = ui
                .painter()
                .layout_no_wrap(g.label.clone(), marker_font.clone(), p.text)
                .size()
                .x;
            g.half_w = text_w * 0.5_f32 + pill_pad_x;
            g.lx = g.x.clamp(
                min_lbl_left + g.half_w,
                (max_lbl_right - g.half_w).max(min_lbl_left + g.half_w),
            );
        }

        // First attempt a small bounded horizontal repel (<= 14px shift from marker x) on tier 0.
        let mut single_row_ok = true;
        if ref_groups.len() > 1 {
            let max_shift = 14.0_f32;
            let mut trial: Vec<f32> = ref_groups.iter().map(|g| g.lx).collect();
            for _ in 0..8 {
                for i in 1..trial.len() {
                    let prev_right = trial[i - 1] + ref_groups[i - 1].half_w;
                    let cur_left = trial[i] - ref_groups[i].half_w;
                    let overlap = (prev_right + lbl_gap) - cur_left;
                    if overlap > 0.0_f32 {
                        let shift = overlap * 0.5_f32;
                        trial[i - 1] -= shift;
                        trial[i] += shift;
                    }
                }
                for (i, g) in ref_groups.iter().enumerate() {
                    let lo = (min_lbl_left + g.half_w).max(g.x - max_shift);
                    let hi = (max_lbl_right - g.half_w).min(g.x + max_shift);
                    trial[i] = if lo <= hi {
                        trial[i].clamp(lo, hi)
                    } else {
                        g.x.clamp(
                            min_lbl_left + g.half_w,
                            (max_lbl_right - g.half_w).max(min_lbl_left + g.half_w),
                        )
                    };
                }
            }
            for i in 1..trial.len() {
                let prev_right = trial[i - 1] + ref_groups[i - 1].half_w;
                let cur_left = trial[i] - ref_groups[i].half_w;
                if prev_right + lbl_gap > cur_left + 0.25_f32 {
                    single_row_ok = false;
                    break;
                }
            }
            if single_row_ok {
                for (i, g) in ref_groups.iter_mut().enumerate() {
                    g.lx = trial[i];
                }
            }
        }

        let mut max_tier = 0usize;
        if !single_row_ok {
            // Stagger colliding markers cleanly across vertical tiers so labels stay anchored
            // right above their vertical dashed lines and NEVER overlap.
            let mut tier_right = [f32::NEG_INFINITY; 3];
            for g in &mut ref_groups {
                g.lx = g.x.clamp(
                    min_lbl_left + g.half_w,
                    (max_lbl_right - g.half_w).max(min_lbl_left + g.half_w),
                );
                let mut assigned = 2usize;
                for (t, last_r) in tier_right.iter_mut().enumerate() {
                    if g.lx - g.half_w >= *last_r + lbl_gap {
                        assigned = t;
                        *last_r = g.lx + g.half_w;
                        break;
                    }
                }
                g.tier = assigned;
                max_tier = max_tier.max(assigned);
            }
        }

        let tier_pitch = 16.0_f32;
        let pad_top = 24.0_f32 + (max_tier as f32) * tier_pitch;
        let usable_h = (rect.height() - pad_top - pad_bot).max(20.0);
        let base_y = rect.bottom() - pad_bot;

        let n_bins = hist.bins.len().max(1);
        let max_count = hist.bins.iter().map(|b| b.2).max().unwrap_or(1).max(1);
        let mid_count = max_count / 2;
        let y_tick_ink = p.ink_on(p.muted, p.plinth);
        let y_tick_font = FontId::monospace(10.0);

        // Top & mid Y-axis call count gridlines and ticks
        let top_grid_y = base_y - usable_h;
        ui.painter().hline(
            (rect.left() + pad_l)..=(rect.right() - pad_r),
            top_grid_y,
            Stroke::new(0.55_f32, p.hairline.gamma_multiply(0.65)),
        );
        ui.painter().text(
            pos2(rect.left() + pad_l - 5.0, top_grid_y),
            Align2::RIGHT_CENTER,
            format!("{max_count}"),
            y_tick_font.clone(),
            y_tick_ink,
        );
        if mid_count > 0 && mid_count < max_count {
            let mid_y = base_y - (mid_count as f32 / max_count as f32) * usable_h;
            ui.painter().hline(
                (rect.left() + pad_l)..=(rect.right() - pad_r),
                mid_y,
                Stroke::new(0.55_f32, p.hairline.gamma_multiply(0.75)),
            );
            ui.painter().text(
                pos2(rect.left() + pad_l - 5.0, mid_y),
                Align2::RIGHT_CENTER,
                format!("{mid_count}"),
                y_tick_font.clone(),
                y_tick_ink,
            );
        }
        ui.painter().hline(
            (rect.left() + pad_l)..=(rect.right() - pad_r),
            base_y,
            Stroke::new(0.8_f32, p.border.gamma_multiply(0.7)),
        );
        ui.painter().text(
            pos2(rect.left() + pad_l - 5.0, base_y),
            Align2::RIGHT_CENTER,
            "0",
            y_tick_font,
            y_tick_ink,
        );

        let slot_w = usable_w / n_bins as f32;
        let bar_w = (slot_w - 2.0).max(4.0);

        for (i, &(lo_ms, hi_ms, count, is_outlier)) in hist.bins.iter().enumerate() {
            let cx = rect.left() + pad_l + (i as f32 + 0.5) * slot_w;
            if count > 0 {
                let h = ((count as f32 / max_count as f32) * usable_h).max(2.5);
                let top_y = (base_y - h).max(rect.top() + pad_top);
                let bar_r = Rect::from_min_max(
                    pos2(cx - bar_w * 0.5, top_y),
                    pos2(cx + bar_w * 0.5, base_y),
                );
                let col = if is_outlier { p.coral } else { p.teal };
                ui.painter()
                    .rect_filled(bar_r, CornerRadius::same(2), col.gamma_multiply(0.86));
            }
            let slot_rect = Rect::from_min_max(
                pos2(cx - slot_w * 0.5, rect.top() + pad_top),
                pos2(cx + slot_w * 0.5, base_y),
            );
            let pct = if hist.sample_count > 0 {
                (count as f64 / hist.sample_count as f64) * 100.0
            } else {
                0.0
            };
            let resp = ui.interact(
                slot_rect,
                ui.id().with(("lat-bin", i, lo_ms)),
                Sense::hover(),
            );
            if resp.hovered() {
                ui.painter().rect_stroke(
                    slot_rect,
                    CornerRadius::same(2),
                    Stroke::new(0.9_f32, p.accent.gamma_multiply(0.75)),
                    StrokeKind::Inside,
                );
                let range_str = if is_log6 && i == 5 {
                    if hist.max_ms > 90_000 {
                        format!("90s+ (up to {})", fmt_duration_ms(hist.max_ms))
                    } else {
                        "90s+".to_owned()
                    }
                } else if is_log6 && i == 0 {
                    "<1s (0ms – 1.0s)".to_owned()
                } else {
                    format!("{} – {}", fmt_duration_ms(lo_ms), fmt_duration_ms(hi_ms))
                };
                resp.on_hover_text(format!(
                    "Latency: {range_str}\nCalls: {} ({:.1}%){}",
                    count,
                    pct,
                    if is_outlier { "\nTail outlier (> P90)" } else { "" },
                ));
            }
        }

        // Paint vertical P50 / P90 / P99 reference markers (deduplicated) with crisp pill tags and leader lines.
        let halo_col = p.plinth.gamma_multiply(0.92);
        let plot_top_y = rect.top() + pad_top;
        for g in &ref_groups {
            let ink = p.ink_on(g.col, p.plinth);
            let mut y = plot_top_y;
            while y < base_y {
                let y2 = (y + 3.5).min(base_y);
                ui.painter().line_segment(
                    [pos2(g.x, y), pos2(g.x, y2)],
                    Stroke::new(3.2_f32, halo_col),
                );
                ui.painter().line_segment(
                    [pos2(g.x, y), pos2(g.x, y2)],
                    Stroke::new(1.4_f32, ink),
                );
                y += 6.5;
            }
            let ly = rect.top() + 9.5 + (g.tier as f32) * tier_pitch;
            let pill_rect =
                Rect::from_center_size(pos2(g.lx, ly), vec2(g.half_w * 2.0, pill_h));
            let tick_y0 = pill_rect.bottom();
            let tick_y1 = plot_top_y - 1.0;
            if tick_y1 > tick_y0 {
                if (g.lx - g.x).abs() > 1.0_f32 {
                    let elbow_y = (tick_y0 + tick_y1) * 0.5_f32;
                    ui.painter().add(Shape::line(
                        vec![
                            pos2(g.lx, tick_y0),
                            pos2(g.lx, elbow_y),
                            pos2(g.x, elbow_y),
                            pos2(g.x, tick_y1),
                        ],
                        Stroke::new(0.85_f32, ink.gamma_multiply(0.70)),
                    ));
                } else {
                    ui.painter().line_segment(
                        [pos2(g.x, tick_y0), pos2(g.x, tick_y1)],
                        Stroke::new(0.85_f32, ink.gamma_multiply(0.70)),
                    );
                }
            }
            let pill_fill = p
                .plinth
                .lerp_to_gamma(g.col, if p.dark { 0.18 } else { 0.12 });
            let pill_ink = p.ink_on(g.col, pill_fill);
            ui.painter()
                .rect_filled(pill_rect, CornerRadius::same(4), pill_fill);
            ui.painter().rect_stroke(
                pill_rect,
                CornerRadius::same(4),
                Stroke::new(0.75_f32, g.col.gamma_multiply(0.55)),
                StrokeKind::Inside,
            );
            ui.painter().text(
                pill_rect.center(),
                Align2::CENTER_CENTER,
                &g.label,
                marker_font.clone(),
                pill_ink,
            );
        }

        // X-axis log-spaced bucket labels (with overlap guard for ultra-narrow panes)
        let axis_ink = p.ink_on(p.muted, p.plinth);
        let axis_font = FontId::monospace(11.0);
        if is_log6 {
            const BUCKET_LABELS: [&str; 6] = ["<1s", "1–3s", "3–10s", "10–30s", "30–90s", "90s+"];
            let mut last_right_x = f32::NEG_INFINITY;
            for (i, lbl) in BUCKET_LABELS.iter().enumerate() {
                let cx = rect.left() + pad_l + (i as f32 + 0.5) * slot_w;
                let g = ui
                    .painter()
                    .layout_no_wrap((*lbl).to_owned(), axis_font.clone(), axis_ink);
                let w = g.size().x;
                let max_lx = (rect.right() - pad_r - w).max(rect.left() + pad_l);
                let lx = (cx - w * 0.5).clamp(rect.left() + pad_l, max_lx);
                if lx >= last_right_x + 4.0 {
                    ui.painter().galley(
                        pos2(lx, rect.bottom() - 12.0 - g.size().y * 0.5),
                        g,
                        axis_ink,
                    );
                    last_right_x = lx + w;
                }
            }
        } else {
            let mid_ms = ((1.0 + hist.max_ms as f64).sqrt() - 1.0)
                .round()
                .max(0.0) as u64;
            ui.painter().text(
                pos2(rect.left() + pad_l, rect.bottom() - 12.0),
                Align2::LEFT_CENTER,
                "0ms",
                axis_font.clone(),
                axis_ink,
            );
            ui.painter().text(
                pos2(rect.left() + pad_l + usable_w * 0.5, rect.bottom() - 12.0),
                Align2::CENTER_CENTER,
                fmt_duration_ms(mid_ms),
                axis_font.clone(),
                axis_ink,
            );
            ui.painter().text(
                pos2(rect.right() - pad_r, rect.bottom() - 12.0),
                Align2::RIGHT_CENTER,
                fmt_duration_ms(hist.max_ms),
                axis_font,
                axis_ink,
            );
        }

        // Compact Decode-Speed sub-strip when measured/effective throughput samples exist
        if has_decode {
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(design::caption("DECODE SPEED", p.muted));
                if let Some(p50) = hist.decode_p50_tok_s {
                    badge(ui, &format!("P50 {p50:.1} tok/s"), p.green, p);
                }
                if let Some(p90) = hist.decode_p90_tok_s {
                    badge(ui, &format!("P90 {p90:.1} tok/s"), p.teal, p);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!(
                            "{} {}",
                            hist.decode_sample_count,
                            plural(hist.decode_sample_count as u64, "sample", "samples")
                        ))
                        .monospace()
                        .size(11.0)
                        .color(p.muted),
                    );
                });
            });
            ui.add_space(3.0);
            let dw = ui.available_width().max(120.0);
            let (drect, _) = ui.allocate_exact_size(vec2(dw, 26.0), Sense::hover());
            ui.painter()
                .rect_filled(drect, CornerRadius::same(5), p.plinth);
            let dn = hist.decode_bins.len().max(1);
            let dmax = hist
                .decode_bins
                .iter()
                .map(|b| b.2)
                .max()
                .unwrap_or(1)
                .max(1);
            let d_usable_w = (drect.width() - 8.0).max(1.0);
            let dslot = d_usable_w / dn as f32;
            let dbar = (dslot - 2.0).max(3.0);
            for (i, &(lo_tps, hi_tps, cnt)) in hist.decode_bins.iter().enumerate() {
                let cx = drect.left() + 4.0 + (i as f32 + 0.5) * dslot;
                if cnt > 0 {
                    let h = ((cnt as f32 / dmax as f32) * (drect.height() - 6.0)).max(2.0);
                    let r = Rect::from_min_max(
                        pos2(cx - dbar * 0.5, drect.bottom() - 3.0 - h),
                        pos2(cx + dbar * 0.5, drect.bottom() - 3.0),
                    );
                    ui.painter()
                        .rect_filled(r, CornerRadius::same(2), p.green.gamma_multiply(0.84));
                }
                let srect = Rect::from_min_max(
                    pos2(cx - dslot * 0.5, drect.top()),
                    pos2(cx + dslot * 0.5, drect.bottom()),
                );
                let dresp = ui.interact(srect, ui.id().with(("dec-bin", i)), Sense::hover());
                if dresp.hovered() {
                    dresp.on_hover_text(format!(
                        "Decode throughput: {:.1} – {:.1} tok/s\nCalls: {}",
                        lo_tps, hi_tps, cnt
                    ));
                }
            }

            // Decode speed P50 / P90 markers + `min / P50 / P90 / max` baseline labels
            let min_tps = hist.decode_bins.first().map(|b| b.0).unwrap_or(0.0);
            let max_tps = hist.decode_bins.last().map(|b| b.1).unwrap_or(min_tps);
            let span_tps = (max_tps - min_tps).max(1e-6);
            let tps_x = |v: f64| -> f32 {
                let f = ((v - min_tps) / span_tps).clamp(0.0, 1.0) as f32;
                drect.left() + 4.0 + f * d_usable_w
            };
            for (val_opt, col) in [
                (hist.decode_p50_tok_s, p.green),
                (hist.decode_p90_tok_s, p.teal),
            ] {
                if let Some(v) = val_opt {
                    let x = tps_x(v);
                    let ink = p.ink_on(col, p.plinth);
                    ui.painter().line_segment(
                        [pos2(x, drect.top() + 2.0), pos2(x, drect.bottom() - 2.0)],
                        Stroke::new(2.8_f32, halo_col),
                    );
                    ui.painter().line_segment(
                        [pos2(x, drect.top() + 2.0), pos2(x, drect.bottom() - 2.0)],
                        Stroke::new(1.3_f32, ink),
                    );
                }
            }

            let (base_rect, _) = ui.allocate_exact_size(vec2(dw, 14.0), Sense::hover());
            let base_font = FontId::monospace(10.0);
            let base_muted = p.ink_on(p.muted, p.panel);
            let fmt_tps = |v: f64| {
                if max_tps < 10.0 {
                    format!("{v:.1}")
                } else {
                    format!("{v:.0}")
                }
            };
            let min_g = ui.painter().layout_no_wrap(
                format!("min {}", fmt_tps(min_tps)),
                base_font.clone(),
                base_muted,
            );
            let max_g = ui.painter().layout_no_wrap(
                format!("max {} tok/s", fmt_tps(max_tps)),
                base_font.clone(),
                base_muted,
            );
            let min_left = base_rect.left() + 2.0;
            let mut last_right = min_left + min_g.size().x;
            let max_left = (base_rect.right() - 2.0 - max_g.size().x).max(last_right + 4.0);
            let by = base_rect.center().y;
            ui.painter()
                .galley(pos2(min_left, by - min_g.size().y * 0.5), min_g, base_muted);
            ui.painter()
                .galley(pos2(max_left, by - max_g.size().y * 0.5), max_g, base_muted);

            // Merge coincident decode P50/P90 labels (< 4px apart) and gently repel when close
            // so both labels display cleanly whenever room exists between `min` and `max`.
            let mut dec_markers: Vec<(String, f32, Color32)> = Vec::with_capacity(2);
            for (lbl, val_opt, col) in [
                ("P50", hist.decode_p50_tok_s, p.green),
                ("P90", hist.decode_p90_tok_s, p.teal),
            ] {
                if let Some(v) = val_opt {
                    let x = tps_x(v);
                    if let Some(prev) = dec_markers.last_mut() {
                        if (x - prev.1).abs() < 4.0_f32 {
                            prev.0.push('/');
                            prev.0.push_str(lbl);
                            prev.1 = (prev.1 + x) * 0.5_f32;
                            prev.2 = col;
                            continue;
                        }
                    }
                    dec_markers.push((lbl.to_owned(), x, col));
                }
            }
            for (lbl, x, col) in dec_markers {
                let ink = p.ink_on(col, p.panel);
                let g = ui.painter().layout_no_wrap(lbl, base_font.clone(), ink);
                let w = g.size().x;
                let lo = last_right + 5.0;
                let hi = max_left - w - 5.0;
                if lo <= hi {
                    let lx = (x - w * 0.5).clamp(lo, hi);
                    ui.painter().galley(pos2(lx, by - g.size().y * 0.5), g, ink);
                    last_right = lx + w;
                }
            }
        }
    });
}

// ───────────────────────────── Daily Activity Strip + Real-Date Timeline ─────────────────────────────

pub(super) fn show_daily_and_timeline_card(
    ui: &mut Ui,
    ctrl: &mut TrackerController,
    r: &TrackerRollup,
    p: theme::Palette,
) {
    let show_daily_strip = r.daily.len() > 1 || ctrl.filter_day_utc.is_some();
    let mut active_modes = r
        .by_billing
        .iter()
        .filter(|(_, b)| b.calls > 0)
        .map(|(&mode, _)| mode);
    let sole_billing_mode = match (active_modes.next(), active_modes.next()) {
        (Some(m), None) => Some(m),
        _ => None,
    };

    let has_true_quota_events = r.series.iter().any(|pt| pt.rate_limited > 0)
        || r.daily.iter().any(|d| d.rate_limited > 0);
    let has_colab_disconnects = r.series.iter().any(|pt| pt.colab_disconnects > 0)
        || r.daily.iter().any(|d| d.colab_disconnects > 0);

    show_instrument_card(ui, p, Some(p.teal), |ui| {
        ui.horizontal_wrapped(|ui| {
            let title = if show_daily_strip {
                "Daily Calendar & Usage Timeline"
            } else {
                "Usage & Cache Timeline"
            };
            ui.label(design::semibold(title, 15.0_f32).color(p.text));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                if has_true_quota_events {
                    legend_dot(ui, "429 / Quota", p.coral, p);
                }
                if has_colab_disconnects {
                    legend_dot(ui, "502 Disconnect", p.amber, p);
                }
                legend_line(ui, "Cache % curve", p.green, p);
                legend_dot(ui, "Output", p.amber, p);
                legend_dot(ui, "Cached in", p.green.gamma_multiply(0.75), p);
                legend_dot(ui, "Fresh in", p.teal, p);
            });
        });
        ui.add_space(6.0);

        // Clickable Daily Calendar Cards (hidden when <= 1 day to avoid redundant 1-day banner)
        if show_daily_strip && !r.daily.is_empty() {
            let max_day_tok = r
                .daily
                .iter()
                .map(|d| d.tokens)
                .max()
                .unwrap_or(1)
                .max(1);
            let mut toggled_day: Option<u64> = None;
            let max_cols = if ui.available_width() >= 780.0 {
                3
            } else if ui.available_width() >= 480.0 {
                2
            } else {
                1
            };
            let per_row = r.daily.len().clamp(1, max_cols);
            for chunk in r.daily.chunks(per_row) {
                ui.columns(per_row, |cols| {
                    for (col_ui, d) in cols.iter_mut().zip(chunk.iter()) {
                        let selected = ctrl.filter_day_utc == Some(d.day_start_unix);
                        let d_429 = d.rate_limited;
                        let d_dc = d.colab_disconnects;
                        let intensity = (d.tokens as f32 / max_day_tok as f32).clamp(0.18, 1.0);
                        let tint = if d_429 > 0 {
                            p.coral
                        } else if d_dc > 0 {
                            p.amber
                        } else {
                            p.teal
                        };
                        let fill = if selected {
                            p.panel
                                .lerp_to_gamma(p.accent, if p.dark { 0.24 } else { 0.15 })
                        } else {
                            p.field
                                .lerp_to_gamma(tint, intensity * if p.dark { 0.12 } else { 0.07 })
                        };
                        let stroke = if selected {
                            Stroke::new(1.25_f32, p.accent)
                        } else if d_429 > 0 {
                            Stroke::new(0.9_f32, p.coral.gamma_multiply(0.55))
                        } else if d_dc > 0 {
                            Stroke::new(0.9_f32, p.amber.gamma_multiply(0.55))
                        } else {
                            Stroke::new(0.8_f32, p.border)
                        };
                        let inner = egui::Frame::new()
                            .fill(fill)
                            .stroke(stroke)
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(egui::Margin::symmetric(11, 7))
                            .show(col_ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 7.0;
                                    ui.label(
                                        design::mono_bold(&d.day_label, 12.0_f32)
                                            .color(p.ink_on(p.text, fill)),
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "{} · {}",
                                            fmt_tokens_with_unknown(
                                                d.tokens,
                                                d.unreported_token_calls,
                                            ),
                                            fmt_market_equiv_usd(
                                                d.market_usd,
                                                d.tokens,
                                                d.unreported_token_calls,
                                            ),
                                        ))
                                        .monospace()
                                        .size(11.0)
                                        .color(p.ink_on(p.accent, fill)),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if d_429 > 0 {
                                            badge(ui, &format!("{d_429}× 429"), p.coral, p);
                                        }
                                        if d_dc > 0 {
                                            badge(
                                                ui,
                                                &format!(
                                                    "{d_dc} {}",
                                                    plural(
                                                        d_dc,
                                                        "502 disconnect",
                                                        "502 disconnects",
                                                    )
                                                ),
                                                p.amber,
                                                p,
                                            );
                                        }
                                        if d_429 == 0 && d_dc == 0 {
                                            ui.label(
                                                RichText::new(format!(
                                                    "{} {}",
                                                    fmt_int(d.calls),
                                                    plural(d.calls, "call", "calls")
                                                ))
                                                .monospace()
                                                .size(11.0)
                                                .color(p.ink_on(p.muted, fill)),
                                            );
                                        }
                                    });
                                });
                                ui.add_space(3.0);
                                let accts = d.accounts.join(", ");
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(format!(
                                            "{}  ·  {}",
                                            clip_str(&accts, 34),
                                            clip_str(&d.primary_purpose, 42)
                                        ))
                                        .size(11.0)
                                        .color(p.ink_on(p.muted, fill)),
                                    )
                                    .truncate(),
                                );
                            });
                        let tr = inner.response.rect;
                        col_ui.painter().rect_filled(
                            Rect::from_min_max(
                                pos2(tr.left() + 1.0, tr.top() + 5.0),
                                pos2(tr.left() + 4.0, tr.bottom() - 5.0),
                            ),
                            CornerRadius::same(2),
                            if selected { p.accent } else { tint },
                        );
                        let resp = inner
                            .response
                            .interact(Sense::click())
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_ui(|ui| {
                                let mut day_err_notes = String::new();
                                if d_429 > 0 {
                                    day_err_notes.push_str(&format!(
                                        "\nRate-limited / quota: {} {}",
                                        d_429,
                                        plural(d_429, "hit", "hits"),
                                    ));
                                }
                                if d_dc > 0 {
                                    day_err_notes.push_str(&format!(
                                        "\nColab / HTTP 502: {} {}",
                                        d_dc,
                                        plural(d_dc, "disconnect", "disconnects"),
                                    ));
                                }
                                ui.label(format!(
                                    "{} ({})\nAccounts: {}\nPrimary purpose: {} ({} {})\nCalls: {} · Tokens: {} ({} cached)\nActual billed: {} · Market API equiv: {}{day_err_notes}\n\nClick to filter Observatory to this day",
                                    d.day_label,
                                    fmt_span(d.first_unix, d.last_unix),
                                    d.accounts.join(", "),
                                    d.primary_purpose,
                                    d.purposes_count,
                                    plural(d.purposes_count as u64, "task", "tasks"),
                                    fmt_int(d.calls),
                                    fmt_tokens_with_unknown(d.tokens, d.unreported_token_calls),
                                    fmt_int(d.cached_tokens),
                                    fmt_billed_or_mode(
                                        d.actual_usd,
                                        d.unreported_cost_calls,
                                        sole_billing_mode,
                                    ),
                                    fmt_market_equiv_usd(
                                        d.market_usd,
                                        d.tokens,
                                        d.unreported_token_calls,
                                    ),
                                ));
                            });
                        if resp.clicked() {
                            toggled_day = Some(d.day_start_unix);
                        }
                    }
                });
                ui.add_space(4.0);
            }
            if let Some(day_u) = toggled_day {
                if ctrl.filter_day_utc == Some(day_u) {
                    ctrl.filter_day_utc = None;
                } else {
                    ctrl.filter_day_utc = Some(day_u);
                }
                ctrl.recompute();
            }
            ui.add_space(8.0);
        }

        if r.series.is_empty() {
            ui.label(
                RichText::new("No invocations recorded in this scope and time window.")
                    .size(12.0)
                    .color(p.muted),
            );
            return;
        }

        let chart_w = ui.available_width().max(160.0);
        let chart_h = 152.0;
        let (rect, _) = ui.allocate_exact_size(vec2(chart_w, chart_h), Sense::hover());

        ui.painter()
            .rect_filled(rect, CornerRadius::same(6), p.plinth);
        let pad_l = 46.0_f32;
        let pad_r = 38.0_f32;
        let pad_top = 14.0_f32;
        let pad_bot = 26.0_f32; // room for real date/time X-axis labels
        let plot_left = rect.left() + pad_l;
        let plot_right = (rect.right() - pad_r).max(plot_left + 20.0);
        let usable_w = (plot_right - plot_left).max(1.0);
        let usable_h = (rect.height() - pad_top - pad_bot).max(1.0);
        let base_y = rect.bottom() - pad_bot;

        let max_tok = r
            .series
            .iter()
            .map(|pt| pt.input_fresh + pt.input_cached + pt.output_tokens)
            .max()
            .unwrap_or(1)
            .max(1);

        let axis_ink = p.ink_on(p.muted, p.plinth);
        let cache_axis_ink = p.ink_on(p.green, p.plinth);
        let y_font = FontId::monospace(10.0);

        for frac in [0.25_f32, 0.50, 0.75, 1.00] {
            let y = base_y - usable_h * frac;
            ui.painter().hline(
                plot_left..=plot_right,
                y,
                Stroke::new(0.6_f32, p.hairline.gamma_multiply(0.75)),
            );
        }
        ui.painter().hline(
            plot_left..=plot_right,
            base_y,
            Stroke::new(0.8_f32, p.border.gamma_multiply(0.7)),
        );

        // Left Y-axis token scale (`max tok`, `mid tok`, `0`) & right Y-axis cache % scale (`100%`, `50%`, `0%`)
        for (frac, tok_lbl, pct_lbl) in [
            (1.0_f32, compact_tokens(max_tok), "100%"),
            (0.5_f32, compact_tokens(max_tok / 2), "50%"),
            (0.0_f32, "0".to_owned(), "0%"),
        ] {
            let y = base_y - usable_h * frac;
            ui.painter().text(
                pos2(plot_left - 5.0, y),
                Align2::RIGHT_CENTER,
                tok_lbl,
                y_font.clone(),
                axis_ink,
            );
            ui.painter().text(
                pos2(plot_right + 5.0, y),
                Align2::LEFT_CENTER,
                pct_lbl,
                y_font.clone(),
                cache_axis_ink,
            );
        }

        let n = r.series.len();
        let slot_w = usable_w / (n as f32);
        let bar_w = (slot_w * 0.68).clamp(4.0, 26.0);
        let mut cache_runs: Vec<Vec<Pos2>> = Vec::new();
        let mut cur_run: Vec<Pos2> = Vec::new();

        // Measure tick label widths dynamically so multi-day labels (e.g. "Dec 7 05:57")
        // never collide with each other or the right-aligned final tick.
        let axis_font = FontId::monospace(11.0);
        let axis_min_gap = 10.0_f32;
        let mut final_galley = (n > 1).then(|| {
            ui.painter().layout_no_wrap(
                r.series[n - 1].axis_label.clone(),
                axis_font.clone(),
                axis_ink,
            )
        });
        let final_label_w = final_galley.as_ref().map(|g| g.size().x).unwrap_or(0.0);
        let final_label_left_x = plot_right - final_label_w;
        let est_tick_w = final_label_w.max(60.0) + axis_min_gap + 12.0;
        let max_ticks = (usable_w / est_tick_w).floor().max(2.0) as usize;
        let label_step = n.div_ceil(max_ticks).max(1);
        let mut last_drawn_right_x = f32::NEG_INFINITY;
        let draw_tick = |painter: &egui::Painter, x: f32, g: std::sync::Arc<egui::Galley>| {
            painter.galley(
                pos2(x, rect.bottom() - 12.0 - g.size().y * 0.5),
                g,
                axis_ink,
            );
        };

        for (i, pt) in r.series.iter().enumerate() {
            let cx = plot_left + (i as f32 + 0.5) * slot_w;
            let total_pt = pt.input_fresh + pt.input_cached + pt.output_tokens;
            let mut cur_y = base_y;

            let stacks = [
                (pt.input_cached, p.green.gamma_multiply(0.78)),
                (pt.input_fresh, p.teal.gamma_multiply(0.85)),
                (pt.output_tokens, p.amber.gamma_multiply(0.90)),
            ];
            for (val, col) in stacks {
                if val == 0 {
                    continue;
                }
                let h = ((val as f64 / max_tok as f64) * usable_h as f64).max(1.5) as f32;
                let top_y = (cur_y - h).max(rect.top() + pad_top);
                let b_rect = Rect::from_min_max(
                    pos2(cx - bar_w * 0.5, top_y),
                    pos2(cx + bar_w * 0.5, cur_y),
                );
                ui.painter()
                    .rect_filled(b_rect, CornerRadius::same(2), col);
                cur_y = top_y;
            }

            let bin_429 = pt.rate_limited;
            let bin_dc = pt.colab_disconnects;
            if bin_429 > 0 && bin_dc > 0 {
                ui.painter()
                    .circle_filled(pos2(cx - 3.5, rect.top() + 7.0), 3.2, p.coral);
                ui.painter()
                    .circle_filled(pos2(cx + 3.5, rect.top() + 7.0), 3.2, p.amber);
            } else if bin_429 > 0 {
                ui.painter()
                    .circle_filled(pos2(cx, rect.top() + 7.0), 3.6, p.coral);
            } else if bin_dc > 0 {
                ui.painter()
                    .circle_filled(pos2(cx, rect.top() + 7.0), 3.6, p.amber);
            }

            if let Some(cr) = pt.cache_ratio {
                let cache_y = base_y - cr * usable_h;
                cur_run.push(pos2(cx, cache_y));
            } else if !cur_run.is_empty() {
                cache_runs.push(std::mem::take(&mut cur_run));
            }

            if i == 0 {
                let g = ui.painter().layout_no_wrap(
                    pt.axis_label.clone(),
                    axis_font.clone(),
                    axis_ink,
                );
                let lx = plot_left;
                last_drawn_right_x = lx + g.size().x;
                draw_tick(ui.painter(), lx, g);
            } else if i + 1 == n {
                if let Some(g) = final_galley.take() {
                    if final_label_left_x >= last_drawn_right_x + axis_min_gap {
                        draw_tick(ui.painter(), final_label_left_x, g);
                    }
                }
            } else if i % label_step == 0 {
                let g = ui.painter().layout_no_wrap(
                    pt.axis_label.clone(),
                    axis_font.clone(),
                    axis_ink,
                );
                let w = g.size().x;
                let left_x = cx - w * 0.5;
                let right_x = cx + w * 0.5;
                if left_x >= last_drawn_right_x + axis_min_gap
                    && right_x + axis_min_gap <= final_label_left_x
                {
                    draw_tick(ui.painter(), left_x, g);
                    last_drawn_right_x = right_x;
                }
            }

            let slot_rect = Rect::from_min_max(
                pos2(cx - slot_w * 0.5, rect.top()),
                pos2(cx + slot_w * 0.5, base_y),
            );
            let slot_resp = ui.interact(
                slot_rect,
                ui.id().with(("llm-bar", i, pt.start_unix)),
                Sense::hover(),
            );
            if slot_resp.hovered() {
                ui.painter().rect_stroke(
                    slot_rect,
                    CornerRadius::same(3),
                    Stroke::new(1.0_f32, p.accent.gamma_multiply(0.65)),
                    StrokeKind::Inside,
                );
                let cache_pct_str = pt
                    .cache_ratio
                    .map(|cr| format!("{:.1}%", cr * 100.0))
                    .unwrap_or_else(|| "unreported".to_owned());
                let mut err_notes = String::new();
                if bin_429 > 0 {
                    err_notes.push_str(&format!(
                        "\n{} rate-limit / quota {} in this window",
                        bin_429,
                        plural(bin_429, "hit", "hits"),
                    ));
                }
                if bin_dc > 0 {
                    err_notes.push_str(&format!(
                        "\n{} HTTP 502 / Colab {} in this window",
                        bin_dc,
                        plural(bin_dc, "disconnect", "disconnects"),
                    ));
                }
                slot_resp.on_hover_text(format!(
                    "When: {}\nAccounts: {}\nPurposes: {}\nCalls: {}  ·  Total: {} tok\nFresh in: {} · Cached in: {} ({cache_pct_str})\nOutput: {}\nActual billed: {} · Market API equiv: {}{err_notes}",
                    pt.span_label,
                    pt.accounts_summary,
                    pt.purposes_summary,
                    pt.calls,
                    fmt_tokens_with_unknown(total_pt, pt.unreported_token_calls),
                    fmt_int(pt.input_fresh),
                    fmt_int(pt.input_cached),
                    fmt_int(pt.output_tokens),
                    fmt_billed_or_mode(
                        pt.actual_usd,
                        pt.unreported_cost_calls,
                        sole_billing_mode,
                    ),
                    fmt_market_equiv_usd(pt.market_usd, total_pt, pt.unreported_token_calls),
                ));
            }
        }

        if !cur_run.is_empty() {
            cache_runs.push(cur_run);
        }
        let curve_halo = p.plinth.gamma_multiply(0.92);
        let curve_ink = if p.dark {
            p.green
        } else {
            p.ink_on(p.green, p.plinth)
        };
        for run in cache_runs {
            if run.len() >= 2 {
                ui.painter()
                    .add(Shape::line(run.clone(), Stroke::new(3.5_f32, curve_halo)));
                ui.painter()
                    .add(Shape::line(run, Stroke::new(1.75_f32, curve_ink)));
            } else if let Some(&pt) = run.first() {
                ui.painter().circle_filled(pt, 3.6_f32, curve_halo);
                ui.painter().circle_filled(pt, 2.5_f32, curve_ink);
            }
        }
    });
}
