use super::super::*;
use super::{output_meaning, scroll_or_inline, tip_badge, InputView, NetworkNode};
use ai_personas::persona_model::Evaluation;

struct ShiftEntry {
    axis: String,
    from: f64,
    current: f64,
    delta: f64,
    reversed: bool,
    driven_by: Vec<String>,
}

pub(super) fn parse_poles<'a>(state: &'a Value, key: &str) -> Vec<(&'a str, f64)> {
    state
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| Some((item.get("axis")?.as_str()?, item.get("value")?.as_f64()?)))
        .collect()
}

fn parse_shifts(state: &Value, key: &str, from_key: &str, reversed_key: &str) -> Vec<ShiftEntry> {
    state
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let axis = item.get("axis")?.as_str()?.to_owned();
            let from = item.get(from_key)?.as_f64()?;
            let current = item.get("current")?.as_f64()?;
            let delta = item.get("delta")?.as_f64()?;
            let reversed = item
                .get(reversed_key)
                .and_then(Value::as_bool)
                .unwrap_or((from * current) < 0.0);
            let driven_by = item
                .get("driven_by")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            Some(ShiftEntry {
                axis,
                from,
                current,
                delta,
                reversed,
                driven_by,
            })
        })
        .collect()
}

pub(super) fn show_poles_strip(
    ui: &mut Ui,
    state: &Value,
    contract: &FeatureContract,
    hue: Color32,
    p: theme::Palette,
) {
    let dominant = parse_poles(state, "dominant_poles");
    let restrained = parse_poles(state, "restrained_poles");
    if dominant.is_empty() && restrained.is_empty() {
        return;
    }
    ui.add_space(2.0_f32);
    design::divider_h(ui);
    ui.add_space(2.0_f32);
    ui.scope(|ui| {
        ui.spacing_mut().interact_size.y = 22.0_f32;
        if !dominant.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 3.0_f32);
                ui.label(design::semibold("Dominant", theme::SMALL_TEXT).color(p.ink(hue)));
                for (axis, val) in &dominant {
                    let tip = match output_meaning(contract, axis) {
                        Some(meaning) => format!("{meaning}\nDominant pole: {val:+.3}"),
                        None => format!("Dominant pole: {val:+.3}"),
                    };
                    tip_badge(ui, &format!("{} {:+.2}", title(axis), val), hue, Some(&tip));
                }
            });
        }
        if !restrained.is_empty() {
            if !dominant.is_empty() {
                ui.add_space(1.5_f32);
            }
            let all_relative_low = restrained.iter().all(|(_, v)| *v > -0.20_f64);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 3.0_f32);
                ui.label(
                    design::semibold(
                        if all_relative_low {
                            "Relative low"
                        } else {
                            "Restrained"
                        },
                        theme::SMALL_TEXT,
                    )
                    .color(if all_relative_low {
                        p.muted
                    } else {
                        p.ink(p.amber)
                    }),
                );
                for (axis, val) in &restrained {
                    let is_relative_low = *val > -0.20_f64;
                    let tint = if is_relative_low { p.muted } else { p.amber };
                    let badge_label = if is_relative_low {
                        format!("{} {:+.2} · rel", title(axis), val)
                    } else {
                        format!("{} {:+.2}", title(axis), val)
                    };
                    let pole_desc = if is_relative_low {
                        format!(
                            "Relative low (lowest in profile, not negative restraint): {val:+.3}"
                        )
                    } else {
                        format!("Restrained pole: {val:+.3}")
                    };
                    let tip = match output_meaning(contract, axis) {
                        Some(meaning) => format!("{meaning}\n{pole_desc}"),
                        None => pole_desc,
                    };
                    tip_badge(ui, &badge_label, tint, Some(&tip));
                }
            });
        }
    });
}

fn show_profile_tensions_card(
    ui: &mut Ui,
    state: &Value,
    contract: &FeatureContract,
    hue: Color32,
    p: theme::Palette,
) -> bool {
    struct Tension<'a> {
        top_axis: &'a str,
        top_value: f64,
        bottom_axis: &'a str,
        bottom_value: f64,
        spread: f64,
    }
    let tensions: Vec<Tension<'_>> = state
        .get("profile_tensions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| {
            Some(Tension {
                top_axis: t.get("top_axis")?.as_str()?,
                top_value: t.get("top_value")?.as_f64()?,
                bottom_axis: t.get("bottom_axis")?.as_str()?,
                bottom_value: t.get("bottom_value")?.as_f64()?,
                spread: t.get("spread")?.as_f64()?,
            })
        })
        .collect();
    if tensions.is_empty() {
        return false;
    }
    let top_ink = p.ink(hue);
    let bottom_ink = p.ink(p.amber);
    card(ui).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        section(ui, "Profile tensions", "Internal polarity");
        for (idx, t) in tensions.iter().enumerate() {
            if idx > 0 {
                ui.add_space(9.0_f32);
            }
            let top_name = title(t.top_axis);
            let bottom_name = title(t.bottom_axis);
            let spread_tip = format!(
                "{top_name} ({:+.3}) vs {bottom_name} ({:+.3})\nSpread: {:.3} of 2.000 max polarity",
                t.top_value, t.bottom_value, t.spread
            );
            ui.horizontal_wrapped(|ui| {
                let top_lbl = ui.label(design::semibold(top_name.as_str(), 15.0_f32).color(top_ink));
                if let Some(m) = output_meaning(contract, t.top_axis) {
                    top_lbl.on_hover_text(m);
                }
                ui.label(
                    RichText::new(format!("{:+.2}", t.top_value))
                        .monospace()
                        .size(12.0_f32)
                        .color(top_ink),
                );
                ui.label(RichText::new("vs").small().color(p.muted));
                let bot_lbl =
                    ui.label(design::semibold(bottom_name.as_str(), 15.0_f32).color(bottom_ink));
                if let Some(m) = output_meaning(contract, t.bottom_axis) {
                    bot_lbl.on_hover_text(m);
                }
                ui.label(
                    RichText::new(format!("{:+.2}", t.bottom_value))
                        .monospace()
                        .size(12.0_f32)
                        .color(bottom_ink),
                );
                tip_badge(
                    ui,
                    &format!("spread {:.2}", t.spread),
                    PURPLE,
                    Some(&spread_tip),
                );
            });
            let (bar_rect, bar_resp) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), 9.0_f32),
                egui::Sense::hover(),
            );
            let painter = ui.painter();
            let track_rect = egui::Rect::from_min_max(
                egui::pos2(bar_rect.left(), bar_rect.top() + 1.5_f32),
                egui::pos2(bar_rect.right(), bar_rect.bottom() - 1.5_f32),
            );
            if p.dark {
                painter.rect_filled(track_rect, 3, p.field);
            } else {
                painter.rect(
                    track_rect,
                    3,
                    p.plinth,
                    Stroke::new(0.85_f32, p.border.lerp_to_gamma(p.muted, 0.60_f32)),
                    egui::StrokeKind::Inside,
                );
            }
            let map_x = |v: f64| -> f32 {
                let norm = ((v.clamp(-1.0, 1.0) + 1.0) * 0.5) as f32;
                track_rect.left() + norm * track_rect.width()
            };
            let lo_x = map_x(t.bottom_value.min(t.top_value));
            let hi_x = map_x(t.bottom_value.max(t.top_value));
            let span_rect = egui::Rect::from_min_max(
                egui::pos2(lo_x, track_rect.top()),
                egui::pos2(hi_x.max(lo_x + 2.0_f32), track_rect.bottom()),
            );
            painter.rect_filled(
                span_rect,
                3,
                top_ink.gamma_multiply(if p.dark { 0.45_f32 } else { 0.70_f32 }),
            );
            let zero_x = track_rect.center().x;
            painter.line_segment(
                [
                    egui::pos2(zero_x, bar_rect.top()),
                    egui::pos2(zero_x, bar_rect.bottom()),
                ],
                Stroke::new(
                    1.0_f32,
                    p.muted.gamma_multiply(if p.dark { 0.65_f32 } else { 0.72_f32 }),
                ),
            );
            let cy = track_rect.center().y;
            painter.circle_filled(egui::pos2(map_x(t.bottom_value), cy), 3.5_f32, bottom_ink);
            painter.circle_filled(egui::pos2(map_x(t.top_value), cy), 3.5_f32, top_ink);
            bar_resp.on_hover_text(&spread_tip);
        }
    });
    true
}

fn humanize_driver(raw: &str, contract: &FeatureContract) -> String {
    let is_axis_id = |tok: &str| {
        contract.inputs.iter().any(|a| a.id == tok)
            || contract.outputs.iter().any(|a| a.id == tok)
            || (tok.contains('_')
                && tok
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
                && tok.bytes().any(|b| b.is_ascii_lowercase()))
    };
    let mut out = String::with_capacity(raw.len() + 8);
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let tok = &raw[start..i];
            if is_axis_id(tok) {
                out.push_str(&title(tok));
                if raw[i..].starts_with(".known")
                    && !bytes
                        .get(i + 6)
                        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
                {
                    out.push_str(" · known");
                    i += 6;
                }
            } else if (start == 0 && matches!(tok, "bias" | "direct" | "hidden"))
                || (tok == "hidden" && bytes.get(i) == Some(&b'['))
            {
                out.push_str(&title(tok));
            } else {
                out.push_str(tok);
            }
        } else if raw[i..].starts_with("->") {
            out.push('→');
            i += 2;
        } else if let Some(ch) = raw[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn show_shifts_card(
    ui: &mut Ui,
    heading: &str,
    subtitle: &str,
    shifts: &[ShiftEntry],
    reversed_label: &str,
    reversed_tip: &str,
    contract: &FeatureContract,
    p: theme::Palette,
) -> bool {
    if shifts.is_empty() {
        return false;
    }
    card(ui).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        section(ui, heading, subtitle);
        for (idx, shift) in shifts.iter().take(6).enumerate() {
            if idx > 0 {
                ui.add_space(6.0_f32);
            }
            let arrow = if shift.delta >= 0.0 { "▲" } else { "▼" };
            let delta_tint = if shift.delta >= 0.0 {
                TEAL
            } else {
                theme::ACCENT
            };
            let formatted_drivers: Vec<String> = shift
                .driven_by
                .iter()
                .map(|d| humanize_driver(d, contract))
                .collect();
            let drivers_tip = if formatted_drivers.is_empty() {
                None
            } else {
                Some(format!(
                    "Forward contributors:\n{}",
                    formatted_drivers.join("\n")
                ))
            };
            let delta_tip = match &drivers_tip {
                Some(d) => format!(
                    "{}: {:+.3} → {:+.3} ({:+.3})\n\n{d}",
                    title(&shift.axis),
                    shift.from,
                    shift.current,
                    shift.delta
                ),
                None => format!(
                    "{}: {:+.3} → {:+.3} ({:+.3})",
                    title(&shift.axis),
                    shift.from,
                    shift.current,
                    shift.delta
                ),
            };
            let draw_row = |ui: &mut Ui, bg_fill: Option<Color32>| {
                let text_col = bg_fill.map_or(p.text, |bg| p.ink_on(p.text, bg));
                let muted_col = bg_fill.map_or(p.muted, |bg| p.ink_on(p.muted, bg));
                ui.horizontal_wrapped(|ui| {
                    let axis_lbl =
                        ui.label(design::semibold(title(&shift.axis), 15.0_f32).color(text_col));
                    if let Some(m) = output_meaning(contract, &shift.axis) {
                        axis_lbl.on_hover_text(m);
                    }
                    ui.label(
                        RichText::new(format!("{:+.2} → {:+.2}", shift.from, shift.current))
                            .monospace()
                            .color(text_col),
                    );
                    tip_badge(
                        ui,
                        &format!("{arrow} {:+.2}", shift.delta),
                        delta_tint,
                        Some(&delta_tip),
                    );
                    if shift.reversed {
                        tip_badge(ui, reversed_label, p.amber, Some(reversed_tip));
                    }
                });
                if !formatted_drivers.is_empty() {
                    let tip_str = drivers_tip.as_deref().unwrap_or("");
                    for driver in formatted_drivers.iter().take(2) {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("↳ {driver}"))
                                    .size(12.0_f32)
                                    .color(muted_col),
                            )
                            .wrap(),
                        )
                        .on_hover_text(tip_str);
                    }
                    if formatted_drivers.len() > 2 {
                        let extra = formatted_drivers.len() - 2;
                        ui.label(
                            RichText::new(format!(
                                "+{extra} more contributor{} (hover)",
                                if extra == 1 { "" } else { "s" }
                            ))
                            .small()
                            .color(muted_col),
                        )
                        .on_hover_text(tip_str);
                    }
                }
            };
            if shift.reversed {
                let callout_fill = p.wash(p.amber);
                let callout_stroke = p.border_for(p.amber);
                egui::Frame::new()
                    .fill(callout_fill)
                    .stroke(Stroke::new(1.0_f32, callout_stroke))
                    .corner_radius(5)
                    .inner_margin(egui::Margin::symmetric(7, 5))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        draw_row(ui, Some(callout_fill));
                    });
            } else {
                draw_row(ui, None);
            }
        }
    });
    true
}

#[derive(Clone)]
pub(super) struct BehavioralStance {
    pub(super) leading_drives: Vec<String>,
    pub(super) restrained_axes: Vec<String>,
    pub(super) discretionary_effect: String,
}

#[derive(Clone)]
pub(super) struct LatestStance {
    pub(super) stance: BehavioralStance,
    pub(super) accepted_utc: String,
    pub(super) basis: String,
    pub(super) judgment_reason: String,
    pub(super) response_ref: String,
    pub(super) has_character_use: bool,
    pub(super) decision: Value,
}

enum StanceAction {
    TracePaths,
    InspectDecision,
    SyncCompass(InputView),
}

enum CausalStripAction {
    JumpWhatIf,
    FocusAxis(String),
    JumpCathedral,
    TraceDecision,
    InspectDecision(String),
}

#[allow(clippy::too_many_arguments)]
fn paint_stance_causal_strip(
    ui: &mut Ui,
    evaluation: &Evaluation,
    ranked_axes: &[(&str, f64)],
    hidden_units: usize,
    latest_stance: Option<&LatestStance>,
    contextual: bool,
    contract: &FeatureContract,
    hue: Color32,
    p: theme::Palette,
) -> Option<CausalStripAction> {
    let dark = p.dark;
    let width = ui.available_width().max(260.0_f32);
    let grid_2x2 = width < 660.0_f32;
    let pad_x = 5.0_f32;
    let pad_y = 4.0_f32;
    let col_gap = 14.0_f32;
    let row_gap = 6.0_f32;
    let plate_h = 26.0_f32;
    let height = if grid_2x2 {
        pad_y * 2.0_f32 + plate_h * 2.0_f32 + row_gap
    } else {
        pad_y * 2.0_f32 + plate_h
    };
    let (strip_rect, _) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());

    // Stage 1: Passing Weather (18 [value, known] channels)
    let total_inputs = contract.inputs.len();
    let known_inputs = evaluation
        .appraisal
        .features
        .values()
        .filter(|f| f.value.is_some_and(f64::is_finite))
        .count();
    let neutral_inputs = evaluation
        .appraisal
        .features
        .values()
        .filter(|f| f.value.is_some_and(|v| v.is_finite() && v.abs() < 1e-6_f64))
        .count();
    let untested_inputs = total_inputs.saturating_sub(known_inputs);
    let weather_primary = if known_inputs == 0 {
        format!("0/{total_inputs} known · {untested_inputs} k=0")
    } else if neutral_inputs > 0 {
        format!("{known_inputs}/{total_inputs} known · {neutral_inputs} calm")
    } else {
        format!("{known_inputs}/{total_inputs} known · {untested_inputs} k=0")
    };
    let weather_tag = if contextual {
        "Ctx".to_owned()
    } else {
        "Base".to_owned()
    };
    let weather_hue = if known_inputs > 0 { TEAL } else { p.muted };
    let weather_tip = format!(
        "1. WEATHER · {known_inputs}/{total_inputs} known ({untested_inputs} untested k=0, {neutral_inputs} checked neutral 0.00·k=1)\nBasis: {}\nClick to inspect or probe all {total_inputs} weather channels in What-If Synth",
        if contextual { "Passing Weather (contextual)" } else { "Climate baseline (all unknown)" }
    );

    // Stage 2: Hidden ReLU Cores
    let firing_units: Vec<(usize, f64)> = (0..hidden_units)
        .filter_map(|i| {
            let v = evaluation.hidden.get(i).copied()?;
            (v.is_finite() && v > 1e-6_f64).then_some((i, v))
        })
        .collect();
    let peak_hidden = firing_units
        .iter()
        .copied()
        .max_by(|a, b| a.1.total_cmp(&b.1));
    let hidden_tag = if hidden_units == 0 {
        "Linear".to_owned()
    } else if let Some((idx, val)) = peak_hidden {
        format!("h{} {val:.2}", idx + 1)
    } else {
        "Dormant".to_owned()
    };
    let hidden_primary = if hidden_units == 0 {
        "Direct linear".to_owned()
    } else {
        format!("{}/{hidden_units} ReLU", firing_units.len())
    };
    let hidden_tip = if hidden_units == 0 {
        "2. HIDDEN · Direct linear model (no hidden ReLU units)\nClick to open Synaptic Cathedral"
            .to_owned()
    } else if firing_units.is_empty() {
        format!(
            "2. HIDDEN · 0/{hidden_units} ReLU units firing under this appraisal\nClick to inspect pathways in Synaptic Cathedral"
        )
    } else {
        let summary = firing_units
            .iter()
            .take(5)
            .map(|(i, v)| format!("h{}={v:.2}", i + 1))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "2. HIDDEN · {}/{hidden_units} ReLU units firing ({summary})\nClick to inspect live pathways in Synaptic Cathedral",
            firing_units.len()
        )
    };

    // Stage 3: Compass Inclination Output (tanh)
    let (compass_primary, compass_axis_id, compass_tip) = match ranked_axes.first().copied() {
        Some((ax_id, val)) => {
            let meaning = output_meaning(contract, ax_id).unwrap_or("");
            let tip = format!(
                "3. COMPASS · {} ({val:+.3})\n{}\nForward output = tanh(bias + direct + hidden)\nClick to focus this axis in Pathway decomposition",
                title(ax_id),
                meaning,
            );
            (
                format!("{} {val:+.2}", widgets::short_axis_label(ax_id)),
                Some(ax_id.to_owned()),
                tip,
            )
        }
        None => (
            "Unavailable".to_owned(),
            None,
            "3. COMPASS · No finite inclination outputs".to_owned(),
        ),
    };
    let compass_tag = "tanh".to_owned();

    // Stage 4: Collapsed Behavioral Stance / Recorded Action
    let stance_basis_mismatch = latest_stance.is_some_and(|l| {
        (contextual && l.basis == "baseline") || (!contextual && l.basis == "contextual")
    });
    let stance_raw_hue = if latest_stance.is_none() {
        p.muted
    } else if stance_basis_mismatch {
        p.amber
    } else {
        TEAL
    };
    let (stance_tag, stance_primary, stance_tip, stance_clickable, stance_can_trace, action_ref) =
        match latest_stance {
            Some(latest) => {
                let tag = latest
                    .accepted_utc
                    .get(11..16)
                    .map(|t| format!("{t}Z"))
                    .unwrap_or_else(|| match latest.basis.as_str() {
                        "baseline" => "Base".to_owned(),
                        "contextual" => "Ctx".to_owned(),
                        _ => "Turn".to_owned(),
                    });
                let first_drive = latest
                    .stance
                    .leading_drives
                    .first()
                    .map(|r| (stance_axis_id(r), clean_stance_axis(r)))
                    .filter(|(_, s)| !s.is_empty());
                let first_restraint = latest
                    .stance
                    .restrained_axes
                    .first()
                    .map(|r| (stance_axis_id(r), clean_stance_axis(r)))
                    .filter(|(_, s)| !s.is_empty());
                let compact_axis = |axis_id: &str, clean: &str| -> String {
                    let short = widgets::short_axis_label(axis_id);
                    if short != "Axis" {
                        short.to_owned()
                    } else {
                        title(clean)
                    }
                };
                let clean_reason = document::excerpt(&latest.judgment_reason, 180);
                let clean_effect = document::excerpt(&latest.stance.discretionary_effect, 180);
                let ops_summary = decision_operations_summary(&latest.decision);
                let primary = if let Some((id, clean)) = first_drive {
                    format!("↑ {}", compact_axis(&id, &clean))
                } else if let Some((id, clean)) = first_restraint {
                    format!("↓ {}", compact_axis(&id, &clean))
                } else if !clean_reason.is_empty() {
                    excerpt(&clean_reason, 28)
                } else if !clean_effect.is_empty() {
                    excerpt(&clean_effect, 28)
                } else if !ops_summary.is_empty() {
                    excerpt(&ops_summary, 28)
                } else {
                    "Decision recorded".to_owned()
                };
                let drives_str = latest
                    .stance
                    .leading_drives
                    .iter()
                    .map(|r| title(&clean_stance_axis(r)))
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ");
                let rest_str = latest
                    .stance
                    .restrained_axes
                    .iter()
                    .map(|r| title(&clean_stance_axis(r)))
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut tip = format!(
                    "4. STANCE / ACTION · {}",
                    latest
                        .accepted_utc
                        .get(5..16)
                        .map(|ts| format!("{ts} UTC"))
                        .unwrap_or_else(|| "Latest decision".to_owned())
                );
                if !drives_str.is_empty() {
                    tip.push_str(&format!("\nDrives: ↑ {drives_str}"));
                }
                if !rest_str.is_empty() {
                    tip.push_str(&format!("\nRestraints: ↓ {rest_str}"));
                }
                if !clean_effect.is_empty() {
                    tip.push_str(&format!("\n“{}”", excerpt(&clean_effect, 140)));
                }
                if !clean_reason.is_empty() {
                    tip.push_str(&format!("\nAction: {clean_reason}"));
                } else if !ops_summary.is_empty() {
                    tip.push_str(&format!("\nAction: {ops_summary}"));
                }
                let r = (!latest.response_ref.is_empty()).then(|| latest.response_ref.clone());
                let clickable = latest.has_character_use || r.is_some();
                if latest.has_character_use {
                    tip.push_str("\nClick to trace neural paths for this decision");
                } else if r.is_some() {
                    tip.push_str("\nClick to inspect the retained decision record");
                }
                (tag, primary, tip, clickable, latest.has_character_use, r)
            }
            None => (
                String::new(),
                "Idle".to_owned(),
                "4. STANCE / ACTION · No accepted decision or behavioral stance recorded for this activity yet".to_owned(),
                false,
                false,
                None,
            ),
        };

    struct StageSpec<'a> {
        eyebrow: &'a str,
        tag: String,
        primary: String,
        raw_hue: Color32,
        accent: Color32,
        tip: String,
        clickable: bool,
    }
    let stages = [
        StageSpec {
            eyebrow: "1. WEATHER",
            tag: weather_tag,
            primary: weather_primary,
            raw_hue: weather_hue,
            accent: p.ink(weather_hue),
            tip: weather_tip,
            clickable: true,
        },
        StageSpec {
            eyebrow: "2. HIDDEN",
            tag: hidden_tag,
            primary: hidden_primary,
            raw_hue: PURPLE,
            accent: p.ink(PURPLE),
            tip: hidden_tip,
            clickable: true,
        },
        StageSpec {
            eyebrow: "3. COMPASS",
            tag: compass_tag,
            primary: compass_primary,
            raw_hue: hue,
            accent: p.ink(hue),
            tip: compass_tip,
            clickable: compass_axis_id.is_some(),
        },
        StageSpec {
            eyebrow: "4. STANCE",
            tag: stance_tag,
            primary: stance_primary,
            raw_hue: stance_raw_hue,
            accent: p.ink(stance_raw_hue),
            tip: stance_tip,
            clickable: stance_clickable,
        },
    ];

    let plate_w = if grid_2x2 {
        ((strip_rect.width() - pad_x * 2.0_f32 - col_gap) * 0.5_f32).max(96.0_f32)
    } else {
        ((strip_rect.width() - pad_x * 2.0_f32 - col_gap * 3.0_f32) / 4.0_f32).max(54.0_f32)
    };
    let plate_rects: [egui::Rect; 4] = std::array::from_fn(|i| {
        if grid_2x2 {
            let col = i % 2;
            let row = i / 2;
            let x0 = strip_rect.left() + pad_x + col as f32 * (plate_w + col_gap);
            let y0 = strip_rect.top() + pad_y + row as f32 * (plate_h + row_gap);
            egui::Rect::from_min_size(egui::pos2(x0, y0), egui::vec2(plate_w, plate_h))
        } else {
            let x0 = strip_rect.left() + pad_x + i as f32 * (plate_w + col_gap);
            egui::Rect::from_min_size(
                egui::pos2(x0, strip_rect.top() + pad_y),
                egui::vec2(plate_w, plate_h),
            )
        }
    });

    // Interactions before painting so hover highlight renders on the same frame
    let mut hovered = [false; 4];
    let mut clicked_stage: Option<usize> = None;
    for (i, stage) in stages.iter().enumerate() {
        let sense = if stage.clickable {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        };
        let mut resp = ui
            .interact(plate_rects[i], ui.id().with(("stance-causal-stage", i)), sense)
            .on_hover_text(&stage.tip);
        if stage.clickable {
            resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        }
        hovered[i] = resp.hovered();
        if stage.clickable && resp.clicked() {
            clicked_stage = Some(i);
        }
    }

    // Paint recessed instrumentarium rail + specular hairline
    let painter = ui.painter_at(strip_rect);
    let well_fill = if dark { p.plinth } else { p.field };
    painter.rect(
        strip_rect,
        7,
        well_fill,
        Stroke::new(1.0_f32, p.border),
        egui::StrokeKind::Inside,
    );
    painter.line_segment(
        [
            egui::pos2(strip_rect.left() + 8.0_f32, strip_rect.top() + 1.0_f32),
            egui::pos2(strip_rect.right() - 8.0_f32, strip_rect.top() + 1.0_f32),
        ],
        Stroke::new(1.0_f32, p.specular),
    );

    // Paint the 4 stage plates (1x4 wide, 2x2 below 660px) with galley-truncated labels
    let show_tag = plate_w >= 196.0_f32;
    for (i, stage) in stages.iter().enumerate() {
        let pr = plate_rects[i];
        let is_hov = hovered[i] && stage.clickable;
        let plate_fill = if is_hov {
            p.panel
                .lerp_to_gamma(stage.accent, if dark { 0.14_f32 } else { 0.09_f32 })
        } else {
            p.panel
        };
        let plate_stroke = if is_hov {
            Stroke::new(1.0_f32, stage.accent.gamma_multiply(0.68_f32))
        } else {
            Stroke::new(0.85_f32, p.border)
        };
        painter.rect(pr, 5, plate_fill, plate_stroke, egui::StrokeKind::Inside);

        // Left vertical jewel bar
        painter.rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(pr.left() + 1.0_f32, pr.top() + 3.0_f32),
                egui::pos2(pr.left() + 3.5_f32, pr.bottom() - 3.0_f32),
            ),
            2,
            stage
                .accent
                .gamma_multiply(if is_hov { 1.0_f32 } else { 0.80_f32 }),
        );

        let cy = pr.center().y;
        let badge_x = pr.left() + 8.0_f32;
        let accent_on_plate = p.ink_on(stage.raw_hue, plate_fill);
        let eyebrow_g = egui::WidgetText::from(
            RichText::new(stage.eyebrow).monospace().size(10.0_f32),
        )
        .into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::FontSelection::Default,
        );
        let eyebrow_sz = eyebrow_g.size();
        painter.galley(
            egui::pos2(badge_x, cy - eyebrow_sz.y * 0.5_f32),
            eyebrow_g,
            accent_on_plate,
        );
        let text_x = badge_x + eyebrow_sz.x + 6.0_f32;
        let tag_g = (show_tag && !stage.tag.is_empty()).then(|| {
            egui::WidgetText::from(RichText::new(&stage.tag).monospace().size(10.0_f32))
                .into_galley(
                    ui,
                    Some(egui::TextWrapMode::Truncate),
                    72.0_f32,
                    egui::FontSelection::Default,
                )
        });
        let right_reserve = tag_g.as_ref().map_or(7.0_f32, |g| g.size().x + 12.0_f32);
        let primary_w = (pr.right() - right_reserve - text_x).max(20.0_f32);
        let primary_col = if is_hov {
            accent_on_plate
        } else if !stage.clickable && i == 3 && latest_stance.is_none() {
            p.ink_on(p.muted, plate_fill)
        } else {
            p.ink_on(p.text, plate_fill)
        };
        let primary_g = egui::WidgetText::from(RichText::new(&stage.primary).size(11.0_f32))
            .into_galley(
                ui,
                Some(egui::TextWrapMode::Truncate),
                primary_w,
                egui::FontSelection::Default,
            );
        let primary_h = primary_g.size().y;
        painter.galley(
            egui::pos2(text_x, cy - primary_h * 0.5_f32),
            primary_g,
            primary_col,
        );
        if let Some(tg) = tag_g {
            let tg_sz = tg.size();
            painter.galley(
                egui::pos2(pr.right() - 6.0_f32 - tg_sz.x, cy - tg_sz.y * 0.5_f32),
                tg,
                p.ink_on(p.muted, plate_fill),
            );
        }

        // Vector chevron bridge between horizontal neighbors
        let draw_horiz = if grid_2x2 {
            i == 0 || i == 2
        } else {
            i + 1 < 4
        };
        if draw_horiz {
            let x_l = pr.right() + 2.0_f32;
            let x_r = plate_rects[i + 1].left() - 2.0_f32;
            let arrow_col = p
                .ink_on(stage.raw_hue, well_fill)
                .gamma_multiply(if dark { 0.78_f32 } else { 0.92_f32 });
            painter.line_segment(
                [egui::pos2(x_l, cy), egui::pos2(x_r - 4.0_f32, cy)],
                Stroke::new(if dark { 1.2_f32 } else { 1.4_f32 }, arrow_col),
            );
            painter.add(egui::Shape::convex_polygon(
                vec![
                    egui::pos2(x_r, cy),
                    egui::pos2(x_r - 5.0_f32, cy - 3.2_f32),
                    egui::pos2(x_r - 5.0_f32, cy + 3.2_f32),
                ],
                arrow_col,
                Stroke::NONE,
            ));
        }
    }
    if grid_2x2 {
        let cx = strip_rect.center().x;
        let y_top = plate_rects[0].bottom() + 1.0_f32;
        let y_bot = plate_rects[2].top() - 1.0_f32;
        if y_bot > y_top + 1.5_f32 {
            let down_col = p
                .ink_on(stages[1].raw_hue, well_fill)
                .gamma_multiply(if dark { 0.78_f32 } else { 0.92_f32 });
            painter.add(egui::Shape::convex_polygon(
                vec![
                    egui::pos2(cx, y_bot),
                    egui::pos2(cx - 3.6_f32, y_top),
                    egui::pos2(cx + 3.6_f32, y_top),
                ],
                down_col,
                Stroke::NONE,
            ));
        }
    }

    match clicked_stage {
        Some(0) => Some(CausalStripAction::JumpWhatIf),
        Some(1) => Some(CausalStripAction::JumpCathedral),
        Some(2) => compass_axis_id.map(CausalStripAction::FocusAxis),
        Some(3) => {
            if stance_can_trace {
                Some(CausalStripAction::TraceDecision)
            } else {
                action_ref.map(CausalStripAction::InspectDecision)
            }
        }
        _ => None,
    }
}

fn clean_stance_axis(raw: &str) -> String {
    raw.trim()
        .trim_start_matches(['↑', '↓'])
        .trim()
        .replace('_', " ")
}

fn stance_axis_id(raw: &str) -> String {
    raw.trim()
        .trim_start_matches(['↑', '↓', '+', '-'])
        .trim()
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn decision_operations_summary(decision: &Value) -> String {
    let categories: Vec<&str> = decision["op_categories"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t.as_str().map(str::trim).filter(|t| !t.is_empty()))
        .collect();
    let tools: Vec<&str> = if !categories.is_empty() {
        categories
    } else {
        decision["operations"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|op| op["tool"].as_str().map(str::trim).filter(|t| !t.is_empty()))
            .collect()
    };
    if tools.is_empty() {
        String::new()
    } else if tools.len() <= 3 {
        format!("Operations: {}", tools.join(", "))
    } else {
        format!(
            "Operations: {} +{} more",
            tools[..3].join(", "),
            tools.len() - 3
        )
    }
}

pub(super) fn synthesize_decision_v4_stance(decision: &Value) -> Option<BehavioralStance> {
    let judgment_reason = s(&decision["judgment"], "reason").trim();
    let reply_text = decision
        .get("reply")
        .or_else(|| decision.get("reply_excerpt"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|t| !t.is_empty());
    let has_reply = reply_text.is_some() || decision["has_reply"].as_bool() == Some(true);
    let ops_summary = decision_operations_summary(decision);
    let cont_text = decision["continuation"]["purpose"]
        .as_str()
        .or_else(|| decision["continuation"]["reason"].as_str())
        .map(str::trim)
        .filter(|t| !t.is_empty());

    let discretionary_effect = if !judgment_reason.is_empty() {
        judgment_reason.to_owned()
    } else if let Some(reply) = reply_text {
        reply.to_owned()
    } else if !ops_summary.is_empty() {
        ops_summary
    } else if let Some(cont) = cont_text {
        cont.to_owned()
    } else if has_reply {
        "Published a reply".to_owned()
    } else {
        String::new()
    };

    let mut leading_drives: Vec<String> = decision
        .get("leading_drives")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .take(3)
        .map(str::to_owned)
        .collect();
    let mut restrained_axes: Vec<String> = decision
        .get("restrained_axes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .take(2)
        .map(str::to_owned)
        .collect();
    if leading_drives.is_empty() && restrained_axes.is_empty() {
        if let Some(st) = decision.get("character_state").filter(|v| v.is_object()) {
            leading_drives = parse_poles(st, "dominant_poles")
                .into_iter()
                .take(3)
                .map(|(axis, _)| axis.to_owned())
                .collect();
            restrained_axes = parse_poles(st, "restrained_poles")
                .into_iter()
                .take(2)
                .map(|(axis, _)| axis.to_owned())
                .collect();
        }
    }

    if discretionary_effect.is_empty()
        && leading_drives.is_empty()
        && restrained_axes.is_empty()
        && !decision["character_use"].is_string()
        && s(decision, "response").is_empty()
    {
        return None;
    }

    Some(BehavioralStance {
        leading_drives,
        restrained_axes,
        discretionary_effect,
    })
}

fn enrich_synthesized_stance(
    latest: &LatestStance,
    character_state: Option<&Value>,
    evaluation: &Evaluation,
    contract: &FeatureContract,
) -> LatestStance {
    if !latest.stance.leading_drives.is_empty() || !latest.stance.restrained_axes.is_empty() {
        return latest.clone();
    }
    let mut enriched = latest.clone();
    if let Some(st) = character_state {
        enriched.stance.leading_drives = parse_poles(st, "dominant_poles")
            .into_iter()
            .take(3)
            .map(|(axis, _)| axis.to_owned())
            .collect();
        enriched.stance.restrained_axes = parse_poles(st, "restrained_poles")
            .into_iter()
            .take(2)
            .map(|(axis, _)| axis.to_owned())
            .collect();
    }
    if enriched.stance.leading_drives.is_empty() && enriched.stance.restrained_axes.is_empty() {
        let mut pos: Vec<(&str, f64)> = Vec::new();
        let mut neg: Vec<(&str, f64)> = Vec::new();
        for ax in &contract.outputs {
            if let Some(v) = evaluation
                .outputs
                .get(&ax.id)
                .map(|o| o.value)
                .filter(|v| v.is_finite())
            {
                if v >= 0.20_f64 {
                    pos.push((ax.id.as_str(), v));
                } else if v <= -0.20_f64 {
                    neg.push((ax.id.as_str(), v));
                }
            }
        }
        pos.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
        neg.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(b.0)));
        enriched.stance.leading_drives = pos
            .into_iter()
            .take(3)
            .map(|(a, _)| a.to_owned())
            .collect();
        enriched.stance.restrained_axes = neg
            .into_iter()
            .take(2)
            .map(|(a, _)| a.to_owned())
            .collect();
    }
    enriched
}

#[allow(clippy::too_many_arguments)]
fn show_latest_stance_card(
    ui: &mut Ui,
    latest: &LatestStance,
    contextual_selected: bool,
    contextual_sync_view: Option<InputView>,
    contract: &FeatureContract,
    hue: Color32,
    p: theme::Palette,
) -> Option<StanceAction> {
    let stance = &latest.stance;
    let dark = p.dark;
    let spine_ink = p.ink(hue);
    let subtitle = latest
        .accepted_utc
        .get(5..16)
        .map(|ts| format!("{ts} UTC"))
        .unwrap_or_else(|| "Latest decision".to_owned());
    let mut action = None;
    let card_resp = card(ui)
        .inner_margin(egui::Margin {
            left: 16,
            right: 12,
            top: 7,
            bottom: 7,
        })
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                ui.label(design::semibold("Latest decision stance", 15.0_f32).color(p.text));
                tip_badge(
                    ui,
                    "DecisionV5",
                    PURPLE,
                    Some("Derived from DecisionV5 work.reason, reply/operations, and dominant compass poles."),
                );
                ui.label(
                    RichText::new(&subtitle)
                        .size(theme::SMALL_TEXT)
                        .color(p.muted),
                );
                if contextual_selected && latest.basis == "baseline" {
                    tip_badge(
                        ui,
                        "Baseline turn",
                        p.amber,
                        Some("The latest decision turn ran at unknown-input baseline; the compass and pathway focus below reflect the selected Recorded contextual appraisal."),
                    );
                    if ui
                        .small_button("Sync compass to stance turn")
                        .on_hover_text(
                            "Switch the left 12-Axis Compass and Pathway decomposition to Baseline so they match this stance turn",
                        )
                        .clicked()
                    {
                        action = Some(StanceAction::SyncCompass(InputView::Baseline));
                    }
                } else if !contextual_selected && latest.basis == "contextual" {
                    tip_badge(
                        ui,
                        "Contextual turn",
                        TEAL,
                        Some("The latest decision turn ran on a contextual appraisal; the compass above reflects the currently selected Baseline view."),
                    );
                    if let Some(ctx_view) = contextual_sync_view {
                        if ui
                            .small_button("Sync compass to stance turn")
                            .on_hover_text(
                                "Switch the left 12-Axis Compass and Pathway decomposition to the recorded contextual appraisal matching this stance turn",
                            )
                            .clicked()
                        {
                            action = Some(StanceAction::SyncCompass(ctx_view));
                        }
                    }
                }
            });
            ui.add_space(4.0_f32);
            let mut has_drives = false;
            let mut has_body = false;
            if !stance.leading_drives.is_empty() || !stance.restrained_axes.is_empty() {
                ui.horizontal_wrapped(|ui| {
                    for raw in &stance.leading_drives {
                        let clean = clean_stance_axis(raw);
                        if clean.is_empty() {
                            continue;
                        }
                        let axis_id = stance_axis_id(raw);
                        let tip = match output_meaning(contract, &axis_id) {
                            Some(meaning) => format!("Leading drive · {meaning}"),
                            None => "Leading drive on latest decision".to_owned(),
                        };
                        tip_badge(ui, &format!("↑ {}", title(&clean)), TEAL, Some(&tip));
                    }
                    for raw in &stance.restrained_axes {
                        let clean = clean_stance_axis(raw);
                        if clean.is_empty() {
                            continue;
                        }
                        let axis_id = stance_axis_id(raw);
                        let tip = match output_meaning(contract, &axis_id) {
                            Some(meaning) => format!("Restrained axis · {meaning}"),
                            None => "Restrained axis on latest decision".to_owned(),
                        };
                        tip_badge(ui, &format!("↓ {}", title(&clean)), p.amber, Some(&tip));
                    }
                });
                has_drives = true;
                has_body = true;
            }
            let clean_effect = document::excerpt(&stance.discretionary_effect, 600);
            if !clean_effect.is_empty() {
                if has_drives {
                    let (conn_rect, _) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), 15.0_f32),
                        egui::Sense::hover(),
                    );
                    let cx = conn_rect.left() + 14.0_f32;
                    let conn_ink =
                        spine_ink.gamma_multiply(if dark { 0.78_f32 } else { 0.85_f32 });
                    let painter = ui.painter();
                    painter.line_segment(
                        [
                            egui::pos2(cx, conn_rect.top() + 1.0_f32),
                            egui::pos2(cx, conn_rect.center().y - 3.5_f32),
                        ],
                        Stroke::new(1.25_f32, conn_ink),
                    );
                    painter.text(
                        egui::pos2(cx, conn_rect.center().y + 1.5_f32),
                        egui::Align2::CENTER_CENTER,
                        "↓",
                        FontId::proportional(11.5_f32),
                        conn_ink,
                    );
                    painter.text(
                        egui::pos2(cx + 11.0_f32, conn_rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        "shapes discretionary voice",
                        FontId::proportional(10.5_f32),
                        p.muted,
                    );
                } else if has_body {
                    ui.add_space(5.0_f32);
                }
                let quote_well = egui::Frame::new()
                    .fill(p.field)
                    .stroke(Stroke::new(
                        1.0_f32,
                        p.border
                            .lerp_to_gamma(spine_ink, if dark { 0.30_f32 } else { 0.34_f32 }),
                    ))
                    .corner_radius(7)
                    .inner_margin(egui::Margin {
                        left: 26,
                        right: 12,
                        top: 7,
                        bottom: 7,
                    })
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.add(
                            egui::Label::new(design::safe_display_italic(
                                clean_effect.as_str(),
                                16.5_f32,
                                p.text,
                            ))
                            .wrap(),
                        );
                    });
                let qr = quote_well.response.rect;
                let q_painter = ui.painter_at(qr);
                let quote_col = spine_ink.gamma_multiply(if dark { 0.36_f32 } else { 0.28_f32 });
                let quote_galley =
                    egui::WidgetText::from(design::display("“", 28.0_f32).color(quote_col))
                        .into_galley(
                            ui,
                            Some(egui::TextWrapMode::Extend),
                            f32::INFINITY,
                            egui::FontSelection::Default,
                        );
                q_painter.galley(
                    egui::pos2(qr.left() + 8.0_f32, qr.top() + 2.0_f32),
                    quote_galley,
                    quote_col,
                );
                has_body = true;
            }
            let judgment_line = document::excerpt(&latest.judgment_reason, 600);
            let effect_norm = clean_effect
                .trim_matches(|c| matches!(c, '"' | '“' | '”'))
                .trim();
            let judgment_norm = judgment_line
                .trim_matches(|c| matches!(c, '"' | '“' | '”'))
                .trim();
            if !judgment_norm.is_empty() && !judgment_norm.eq_ignore_ascii_case(effect_norm) {
                if has_body {
                    ui.add_space(6.0_f32);
                }
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                    ui.label(
                        design::semibold("Action →", theme::SMALL_TEXT - 0.5_f32)
                            .color(p.ink(TEAL)),
                    );
                    ui.add(
                        egui::Label::new(
                            RichText::new(&judgment_line)
                                .size(theme::SMALL_TEXT - 0.5_f32)
                                .color(p.muted),
                        )
                        .truncate(),
                    )
                    .on_hover_text(&judgment_line);
                });
                has_body = true;
            }
            if latest.has_character_use || !latest.response_ref.is_empty() {
                if has_body {
                    ui.add_space(8.0_f32);
                }
                ui.horizontal_wrapped(|ui| {
                    if latest.has_character_use
                        && ui
                            .small_button("Trace neural paths…")
                            .on_hover_text(
                                "Inspect the forward pathways from appraisal inputs through hidden units into this decision",
                            )
                            .clicked()
                    {
                        action = Some(StanceAction::TracePaths);
                    }
                    if !latest.response_ref.is_empty()
                        && ui
                            .small_button("Inspect decision ↗")
                            .on_hover_text("Open the complete retained decision record")
                            .clicked()
                    {
                        action = Some(StanceAction::InspectDecision);
                    }
                });
            }
        });
    let cr = card_resp.response.rect;
    ui.painter().rect_filled(
        egui::Rect::from_min_max(
            egui::pos2(cr.left() + 1.0_f32, cr.top() + 6.0_f32),
            egui::pos2(cr.left() + 4.0_f32, cr.bottom() - 6.0_f32),
        ),
        2,
        spine_ink,
    );
    action
}

impl App {
    /// Lens 1: `Stance & Voice` — Causal Voice Ribbon + inline auto-selected decision path
    /// decomposition + live situational & recent shifts + tensions + compact 2-col inclinations.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn character_stance_lens(
        &mut self,
        ui: &mut Ui,
        person: &Value,
        character: &data::Character,
        contract: &FeatureContract,
        base_eval_pair: Option<&(Evaluation, bool)>,
        character_state: Option<&Value>,
        latest_stance: Option<&LatestStance>,
        avail_h: f32,
        split: bool,
    ) {
        let scroll_id = egui::Id::new(("mind-lens-stance", &self.persona, &self.work));
        scroll_or_inline(
            ui,
            scroll_id,
            split,
            Some((avail_h - 4.0_f32).max(200.0_f32)),
            |ui| {
                let Some((evaluation, contextual)) = base_eval_pair else {
                    let detail = if self.character_input == InputView::Recorded {
                        "A recorded evaluation is unavailable for this persona in this activity."
                    } else {
                        "The next numerical input is unavailable for this activity."
                    };
                    let mut switch_baseline = false;
                    design::state_card(
                        ui,
                        design::StateKind::Empty,
                        "Evaluation unavailable",
                        detail,
                        |ui| {
                            if self.character_input != InputView::Baseline
                                && ui.small_button("View Baseline").clicked()
                            {
                                switch_baseline = true;
                            }
                        },
                    );
                    if switch_baseline {
                        self.character_input = InputView::Baseline;
                        let manual_id = egui::Id::new((
                            "character-input-manual",
                            &self.root,
                            &self.persona,
                            &self.work,
                        ));
                        ui.data_mut(|d| d.insert_temp(manual_id, InputView::Baseline));
                        ui.ctx().request_repaint();
                    }
                    return;
                };
                let contextual = *contextual;
                let p = theme::palette(ui);
                let hue = self.color(&self.persona);
                let same_model = evaluation.model == character.baseline.model;

                let recent_shifts: Vec<ShiftEntry> = character_state
                    .map(|st| parse_shifts(st, "recent_shifts", "previous", "reversed_from_previous"))
                    .unwrap_or_default();
                let situational_shifts: Vec<ShiftEntry> = if let Some(st) = character_state {
                    parse_shifts(
                        st,
                        "situational_shifts",
                        "baseline",
                        "reversed_from_baseline",
                    )
                } else if contextual {
                    let mut shifts: Vec<ShiftEntry> = contract
                        .outputs
                        .iter()
                        .filter_map(|axis| {
                            let cur = evaluation.outputs.get(&axis.id)?.value;
                            let base = character.baseline.outputs.get(&axis.id)?.value;
                            let delta = cur - base;
                            (delta.abs() >= 0.01_f64).then(|| ShiftEntry {
                                axis: axis.id.clone(),
                                from: base,
                                current: cur,
                                delta,
                                reversed: (base * cur) < 0.0_f64,
                                driven_by: Vec::new(),
                            })
                        })
                        .collect();
                    shifts.sort_by(|a, b| {
                        b.delta
                            .abs()
                            .total_cmp(&a.delta.abs())
                            .then_with(|| a.axis.cmp(&b.axis))
                    });
                    shifts
                } else {
                    Vec::new()
                };

                // Rank active inclination axes first so the top Causal Strip and inline Pathway focus stay synchronized
                let mut ranked_axes: Vec<(&str, f64)> = contract
                    .outputs
                    .iter()
                    .filter_map(|ax| {
                        let v = evaluation.outputs.get(&ax.id)?.value;
                        v.is_finite().then_some((ax.id.as_str(), v))
                    })
                    .collect();
                ranked_axes.sort_by(|a, b| b.1.abs().total_cmp(&a.1.abs()));
                let focus_id = egui::Id::new((
                    "stance-inline-path-axis",
                    &self.root,
                    &self.persona,
                    &self.work,
                ));

                // Resolve DecisionV5 stance with active character_state poles
                let resolved_stance_owned = latest_stance
                    .map(|l| enrich_synthesized_stance(l, character_state, evaluation, contract));
                let effective_stance = resolved_stance_owned.as_ref();

                // 0. Compact Painted `Trait → Hidden → Stance → Action` Causal Chain Ribbon (~32px)
                let mut causal_action = paint_stance_causal_strip(
                    ui,
                    evaluation,
                    &ranked_axes,
                    character.model.hidden_units,
                    effective_stance,
                    contextual,
                    contract,
                    hue,
                    p,
                );
                if let Some(CausalStripAction::FocusAxis(ax_id)) = &causal_action {
                    ui.data_mut(|d| d.insert_temp(focus_id, ax_id.clone()));
                    causal_action = None;
                }
                ui.add_space(5.0_f32);

                // 1. Causal Voice Ribbon (Latest behavioral stance pull-quote)
                let contextual_sync_view = if !contextual {
                    if self
                        .evaluation(InputView::Recorded)
                        .is_some_and(|(_, is_ctx)| is_ctx)
                    {
                        Some(InputView::Recorded)
                    } else if self
                        .evaluation(InputView::Next)
                        .is_some_and(|(_, is_ctx)| is_ctx)
                    {
                        Some(InputView::Next)
                    } else {
                        None
                    }
                } else {
                    None
                };
                let mut stance_action = None;
                if let Some(latest) = effective_stance {
                    stance_action = show_latest_stance_card(
                        ui,
                        latest,
                        contextual,
                        contextual_sync_view,
                        contract,
                        hue,
                        p,
                    );
                    ui.add_space(5.0_f32);
                }

                // 2. Inline Auto-Selected Pathway Decomposition (via character_paths.rs!)
                // Sync cleanly with any axis pinned in `Synaptic Cathedral`.
                let cathedral_pin_id = egui::Id::new((
                    "synaptic-cathedral-pin",
                    &self.root,
                    &self.persona,
                    &self.work,
                ));
                let cathedral_pinned_axis: Option<&str> = ui
                    .data(|d| d.get_temp::<Option<NetworkNode>>(cathedral_pin_id).flatten())
                    .and_then(|node| match node {
                        NetworkNode::Output(idx) => contract.outputs.get(idx).map(|o| o.id.as_str()),
                        _ => None,
                    });
                let default_axis = ranked_axes.first().map(|(id, _)| (*id).to_owned());
                let mut selected_axis = ui
                    .data(|d| d.get_temp::<String>(focus_id))
                    .filter(|id| contract.outputs.iter().any(|o| o.id == *id))
                    .or_else(|| cathedral_pinned_axis.map(str::to_owned))
                    .or(default_axis);

                if same_model {
                    if let Some(active_axis) = selected_axis.clone() {
                        // Symmetric Steering: Dominant top-3 · Relative low bottom-2 (tagged `rel-low` when > +0.20) · Spread
                        let mut signed_axes: Vec<(&str, f64)> = ranked_axes.clone();
                        signed_axes.sort_by(|a, b| b.1.total_cmp(&a.1));
                        let dominant_axes: Vec<(&str, f64)> =
                            signed_axes.iter().copied().take(3).collect();
                        let low_axes: Vec<(&str, f64)> = signed_axes
                            .iter()
                            .rev()
                            .copied()
                            .filter(|(id, _)| !dominant_axes.iter().any(|(d, _)| d == id))
                            .take(2)
                            .collect();
                        let spread_opt = signed_axes
                            .first()
                            .zip(signed_axes.last())
                            .map(|(hi, lo)| (hi.1 - lo.1).max(0.0_f64));
                        let active_in_lists = dominant_axes
                            .iter()
                            .chain(low_axes.iter())
                            .any(|(id, _)| *id == active_axis.as_str());
                        let extra_active: Option<(&str, f64)> = if active_in_lists {
                            None
                        } else {
                            ranked_axes
                                .iter()
                                .copied()
                                .find(|(id, _)| *id == active_axis.as_str())
                        };

                        let mut render_focus_chip = |ui: &mut Ui,
                                                     ax_id: &str,
                                                     val: f64,
                                                     is_rel_low: bool| {
                            let sel = active_axis == ax_id;
                            let from_cathedral = cathedral_pinned_axis == Some(ax_id);
                            let ax_col = if is_rel_low {
                                p.ink(p.amber)
                            } else if val >= 0.0_f64 {
                                p.ink(TEAL)
                            } else {
                                p.ink(theme::ACCENT)
                            };
                            let rel_tag = if is_rel_low && val > 0.20_f64 {
                                " rel-low"
                            } else {
                                ""
                            };
                            let label = if from_cathedral {
                                format!("● {} {val:+.2}{rel_tag}", widgets::short_axis_label(ax_id))
                            } else {
                                format!("{} {val:+.2}{rel_tag}", widgets::short_axis_label(ax_id))
                            };
                            let mut resp = ui.selectable_label(
                                sel,
                                RichText::new(label)
                                    .monospace()
                                    .size(11.0_f32)
                                    .color(if sel { p.text } else { ax_col }),
                            );
                            if from_cathedral {
                                resp = resp.on_hover_text(
                                    "Carried from pinned Synaptic Cathedral focus · click another axis to switch",
                                );
                            } else if is_rel_low && val > 0.20_f64 {
                                resp = resp.on_hover_text(format!(
                                    "{} ({val:+.3}) — lowest relative inclination in this climate despite positive sign",
                                    title(ax_id)
                                ));
                            }
                            if resp.clicked() {
                                selected_axis = Some(ax_id.to_owned());
                                ui.data_mut(|d| {
                                    d.insert_temp(focus_id, ax_id.to_owned());
                                    if cathedral_pinned_axis.is_some() {
                                        if let Some(out_idx) =
                                            contract.outputs.iter().position(|o| o.id == ax_id)
                                        {
                                            d.insert_temp(
                                                cathedral_pin_id,
                                                Some(NetworkNode::Output(out_idx)),
                                            );
                                        }
                                    }
                                });
                            }
                        };

                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 3.0_f32);
                            ui.label(
                                RichText::new("Dominant:")
                                    .size(11.0_f32)
                                    .color(p.muted),
                            );
                            for &(ax_id, val) in &dominant_axes {
                                render_focus_chip(ui, ax_id, val, false);
                            }
                            if !low_axes.is_empty() {
                                ui.label(RichText::new("·").size(11.0_f32).color(p.muted));
                                ui.label(
                                    RichText::new("Relative low:")
                                        .size(11.0_f32)
                                        .color(p.muted),
                                );
                                for &(ax_id, val) in &low_axes {
                                    render_focus_chip(ui, ax_id, val, true);
                                }
                            }
                            if let Some((ax_id, val)) = extra_active {
                                ui.label(RichText::new("·").size(11.0_f32).color(p.muted));
                                render_focus_chip(ui, ax_id, val, false);
                            }
                            if let Some(sp) = spread_opt {
                                design::pill_tag(
                                    ui,
                                    &format!("Spread {sp:.2}"),
                                    p.muted,
                                    true,
                                    false,
                                )
                                .on_hover_text(
                                    "Symmetric steering spread (highest − lowest inclination across all 12 axes)",
                                );
                            }
                        });
                        ui.add_space(3.0_f32);
                        if let Some(axis_now) = selected_axis.as_deref() {
                            character_paths::inline_axis_decomposition(
                                ui,
                                &character.model,
                                contract,
                                &evaluation.appraisal,
                                axis_now,
                                hue,
                            );
                            // Visual pre-tanh sum (Σ) vs post-tanh diamond pin (y = tanh(Σ)) on a non-clipping scale
                            if let Some(out) = evaluation.outputs.get(axis_now) {
                                let pre = out.bias + out.direct + out.interaction;
                                let post = out.value;
                                if pre.is_finite() && post.is_finite() {
                                    ui.add_space(3.0_f32);
                                    let scale_max = pre.abs().max(1.25_f64).ceil().max(1.5_f64);
                                    let dark = p.dark;
                                    let bar_w = ui.available_width().max(200.0_f32);
                                    let (grect, gresp) = ui.allocate_exact_size(
                                        egui::vec2(bar_w, 26.0_f32),
                                        egui::Sense::hover(),
                                    );
                                    let gp = ui.painter_at(grect);
                                    let gbg = if dark { p.plinth } else { p.field };
                                    gp.rect(
                                        grect,
                                        5.0_f32,
                                        gbg,
                                        Stroke::new(0.85_f32, p.border),
                                        egui::StrokeKind::Inside,
                                    );
                                    let left_lbl = format!("Σ = {pre:+.3}");
                                    let right_lbl = format!("y = tanh(Σ) = {post:+.3}");
                                    let pre_ink = p.ink_on(PURPLE, gbg);
                                    let post_ink = p.ink_on(
                                        if post >= 0.0_f64 { hue } else { theme::ACCENT },
                                        gbg,
                                    );
                                    let lg = gp.layout_no_wrap(
                                        left_lbl,
                                        FontId::monospace(10.0_f32),
                                        pre_ink,
                                    );
                                    let rg = gp.layout_no_wrap(
                                        right_lbl,
                                        FontId::monospace(10.0_f32),
                                        post_ink,
                                    );
                                    let cy = grect.center().y;
                                    gp.galley(
                                        egui::pos2(grect.left() + 8.0_f32, cy - lg.size().y * 0.5_f32),
                                        lg.clone(),
                                        pre_ink,
                                    );
                                    gp.galley(
                                        egui::pos2(
                                            grect.right() - 8.0_f32 - rg.size().x,
                                            cy - rg.size().y * 0.5_f32,
                                        ),
                                        rg.clone(),
                                        post_ink,
                                    );
                                    let tx0 = grect.left() + 16.0_f32 + lg.size().x;
                                    let tx1 = grect.right() - 16.0_f32 - rg.size().x;
                                    if tx1 - tx0 >= 44.0_f32 {
                                        let x_for = |v: f64| -> f32 {
                                            let t = ((v / scale_max).clamp(-1.0_f64, 1.0_f64) as f32
                                                + 1.0_f32)
                                                * 0.5_f32;
                                            egui::lerp(tx0..=tx1, t)
                                        };
                                        let x_zero = x_for(0.0_f64);
                                        let x_neg1 = x_for(-1.0_f64);
                                        let x_pos1 = x_for(1.0_f64);
                                        let track = egui::Rect::from_min_max(
                                            egui::pos2(tx0, cy - 3.0_f32),
                                            egui::pos2(tx1, cy + 3.0_f32),
                                        );
                                        gp.rect_filled(
                                            track,
                                            2.5_f32,
                                            if dark { p.field } else { p.panel },
                                        );
                                        gp.rect_stroke(
                                            track,
                                            2.5_f32,
                                            Stroke::new(
                                                0.8_f32,
                                                if dark {
                                                    p.border
                                                } else {
                                                    p.border.lerp_to_gamma(p.muted, 0.58_f32)
                                                },
                                            ),
                                            egui::StrokeKind::Inside,
                                        );
                                        // [-1, +1] tanh output envelope ticks
                                        for tick_x in [x_neg1, x_pos1] {
                                            gp.line_segment(
                                                [
                                                    egui::pos2(tick_x, cy - 6.0_f32),
                                                    egui::pos2(tick_x, cy + 6.0_f32),
                                                ],
                                                Stroke::new(
                                                    0.85_f32,
                                                    p.muted.gamma_multiply(if dark {
                                                        0.55_f32
                                                    } else {
                                                        0.68_f32
                                                    }),
                                                ),
                                            );
                                        }
                                        gp.line_segment(
                                            [
                                                egui::pos2(x_zero, cy - 7.0_f32),
                                                egui::pos2(x_zero, cy + 7.0_f32),
                                            ],
                                            Stroke::new(1.0_f32, p.muted.gamma_multiply(0.85_f32)),
                                        );
                                        let x_pre = x_for(pre);
                                        let x_post = x_for(post);
                                        // Pre-tanh Σ bar + hairline pin
                                        if (x_pre - x_zero).abs() >= 1.0_f32 {
                                            gp.rect_filled(
                                                egui::Rect::from_min_max(
                                                    egui::pos2(x_zero.min(x_pre), cy - 2.2_f32),
                                                    egui::pos2(x_zero.max(x_pre), cy + 2.2_f32),
                                                ),
                                                1.5_f32,
                                                pre_ink.gamma_multiply(if dark { 0.45_f32 } else { 0.72_f32 }),
                                            );
                                        }
                                        gp.line_segment(
                                            [
                                                egui::pos2(x_pre, cy - 7.0_f32),
                                                egui::pos2(x_pre, cy + 7.0_f32),
                                            ],
                                            Stroke::new(1.6_f32, pre_ink),
                                        );
                                        // Post-tanh y diamond pin
                                        let dr = 4.2_f32;
                                        gp.add(egui::Shape::convex_polygon(
                                            vec![
                                                egui::pos2(x_post, cy - dr),
                                                egui::pos2(x_post + dr, cy),
                                                egui::pos2(x_post, cy + dr),
                                                egui::pos2(x_post - dr, cy),
                                            ],
                                            post_ink,
                                            Stroke::new(1.0_f32, gbg),
                                        ));
                                    }
                                    gresp.on_hover_text(format!(
                                        "{} · Pre-tanh linear sum vs Post-tanh inclination\nPre-tanh Σ = bias ({:+.3}) + direct ({:+.3}) + hidden ({:+.3}) = {pre:+.3}\nPost-tanh y = tanh(Σ) = {post:+.3} (bounded within [−1, +1]; non-clipping axis scale ±{scale_max:.1})",
                                        title(axis_now),
                                        out.bias,
                                        out.direct,
                                        out.interaction,
                                    ));
                                }
                            }
                        }
                        ui.add_space(7.0_f32);
                    }
                }

                // 3. Shifts & Profile Tensions
                if show_shifts_card(
                    ui,
                    "Live situational shifts",
                    "Baseline → Current",
                    &situational_shifts,
                    "↔ Reversed from baseline",
                    "Sign flipped relative to the unknown-input baseline (reversed_from_baseline)",
                    contract,
                    p,
                ) {
                    ui.add_space(10.0_f32);
                }
                if show_shifts_card(
                    ui,
                    "Recent shifts",
                    "Prior eval → Current",
                    &recent_shifts,
                    "↔ Reversed",
                    "Sign flipped compared to the prior evaluation (reversed_from_previous)",
                    contract,
                    p,
                ) {
                    ui.add_space(10.0_f32);
                }
                if let Some(state) = character_state {
                    if show_profile_tensions_card(ui, state, contract, hue, p) {
                        ui.add_space(10.0_f32);
                    }
                }

                // 4. Compact 2-Column 12-Axis Forward Inclinations (all 12 rows clickable for Pathway Decomposition)
                let mut clicked_forward_axis: Option<String> = None;
                card(ui).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    section(ui, "Forward inclinations", "−1 … +1 · click row to decompose");
                    clicked_forward_axis =
                        self.output_bars_grid(ui, evaluation, contract, selected_axis.as_deref());
                });
                if let Some(ax_id) = clicked_forward_axis {
                    ui.data_mut(|d| {
                        d.insert_temp(focus_id, ax_id.clone());
                        if cathedral_pinned_axis.is_some() {
                            if let Some(out_idx) =
                                contract.outputs.iter().position(|o| o.id == ax_id)
                            {
                                d.insert_temp(
                                    cathedral_pin_id,
                                    Some(NetworkNode::Output(out_idx)),
                                );
                            }
                        }
                    });
                    ui.ctx().request_repaint();
                }
                ui.add_space(10.0_f32);

                // 5. Authored Intent & Starting Profile + Collapsible 18 Appraisal Inputs
                card(ui).show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(8.0_f32, 3.0_f32);
                        eyebrow(ui, "Authored intent");
                        design::pill_tag(
                            ui,
                            "Archive note · not prompt weight",
                            p.muted,
                            false,
                            false,
                        )
                        .on_hover_text(
                            "Stored author intent provenance for this model revision — live forward decisions are computed strictly from canonical (U, c, b, W, V) weights, never injected as a hidden system prompt.",
                        );
                    });
                    ui.add_space(4.0_f32);
                    egui::Frame::new()
                        .fill(p.field)
                        .stroke(Stroke::new(1.0_f32, p.border))
                        .corner_radius(6)
                        .inner_margin(egui::Margin::symmetric(10, 7))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.scope(|ui| {
                                ui.style_mut()
                                    .text_styles
                                    .insert(egui::TextStyle::Body, FontId::proportional(13.0_f32));
                                let prev_clip_margin = ui.visuals().clip_rect_margin;
                                ui.visuals_mut().clip_rect_margin = 0.0_f32;
                                let scroll_out = egui::ScrollArea::vertical()
                                    .id_salt(("authored-intent-scroll", &self.persona))
                                    .max_height(150.0_f32)
                                    .scroll_bar_visibility(
                                        egui::scroll_area::ScrollBarVisibility::AlwaysVisible,
                                    )
                                    .show(ui, |ui| {
                                        document::message_markdown(ui, &character.model.intent);
                                    });
                                ui.visuals_mut().clip_rect_margin = prev_clip_margin;
                                let overflows_bottom = scroll_out.state.offset.y
                                    + scroll_out.inner_rect.height()
                                    + 2.0_f32
                                    < scroll_out.content_size.y;
                                let vp = scroll_out.inner_rect;
                                if overflows_bottom && vp.is_finite() && vp.is_positive() {
                                    let fade_h = 20.0_f32.min(vp.height() * 0.30_f32);
                                    let fade_rect = egui::Rect::from_min_max(
                                        egui::pos2(vp.left(), vp.bottom() - fade_h),
                                        vp.max,
                                    );
                                    if fade_h.is_finite()
                                        && fade_h > 1.0_f32
                                        && vp.width() > 1.0_f32
                                        && fade_rect.is_finite()
                                        && fade_rect.is_positive()
                                    {
                                        let clip = ui.clip_rect().intersect(vp);
                                        if clip.is_positive() {
                                            let mut mesh = egui::Mesh::default();
                                            let top_c = Color32::from_rgba_unmultiplied(
                                                p.field.r(),
                                                p.field.g(),
                                                p.field.b(),
                                                0,
                                            );
                                            let bot_c = Color32::from_rgba_unmultiplied(
                                                p.field.r(),
                                                p.field.g(),
                                                p.field.b(),
                                                238,
                                            );
                                            mesh.colored_vertex(fade_rect.left_top(), top_c);
                                            mesh.colored_vertex(fade_rect.right_top(), top_c);
                                            mesh.colored_vertex(fade_rect.right_bottom(), bot_c);
                                            mesh.colored_vertex(fade_rect.left_bottom(), bot_c);
                                            mesh.add_triangle(0, 1, 2);
                                            mesh.add_triangle(0, 2, 3);
                                            ui.painter().with_clip_rect(clip).add(mesh);
                                        }
                                    }
                                }
                            });
                        });
                    ui.add_space(8.0_f32);
                    ui.collapsing("Starting profile & attribution", |ui| {
                        let epoch_now = person["epoch"].as_u64().unwrap_or(0);
                        let origin_val = person.get("origin");
                        let parsed_origin: ai_personas::neural::protocol::PersonaOrigin = origin_val
                            .cloned()
                            .and_then(|v| serde_json::from_value(v).ok())
                            .unwrap_or_default();
                        ui.horizontal_wrapped(|ui| {
                            ui.small(format!("From {}", s(person, "seed_author")));
                            match &parsed_origin {
                                ai_personas::neural::protocol::PersonaOrigin::FreshSeed => {
                                    tip_badge(
                                        ui,
                                        "Origin · Fresh Seed",
                                        TEAL,
                                        Some("Born from a starting prose seed; Epoch 1 weights authored by the persona."),
                                    );
                                }
                                ai_personas::neural::protocol::PersonaOrigin::ImportedProse { source } => {
                                    tip_badge(
                                        ui,
                                        "Origin · Imported Prose",
                                        PURPLE,
                                        Some(&format!(
                                            "Imported prose bio from {source}; retired to origin archive after Epoch 1 activation."
                                        )),
                                    );
                                }
                                ai_personas::neural::protocol::PersonaOrigin::ImportedCompass {
                                    package_digest,
                                    source,
                                } => {
                                    tip_badge(
                                        ui,
                                        "Origin · Imported Compass",
                                        p.amber,
                                        Some(&format!(
                                            "Imported pre-existing compass ({}) from {source} at Epoch 1. Fresh live proof is required in this workspace.",
                                            package_digest.chars().take(12).collect::<String>()
                                        )),
                                    );
                                }
                            }
                        });
                        if epoch_now >= 1 {
                            ui.add_space(3.0_f32);
                            ui.label(
                                RichText::new(
                                    "Retired seed provenance (Epoch ≥ 1): this starting profile is archived history only — live decisions are steered by active numerical weights, never by injecting retired seed prose as a ghost second system prompt.",
                                )
                                .size(11.0_f32)
                                .color(p.muted),
                            );
                        }
                        ui.add_space(3.0_f32);
                        document::message_markdown(ui, s(person, "seed"));
                    });
                    ui.add_space(4.0_f32);
                    let mut known_axes = Vec::new();
                    let mut unknown_axes = Vec::new();
                    for axis in &contract.inputs {
                        let feature = evaluation.appraisal.features.get(&axis.id);
                        if feature.and_then(|f| f.value).is_some_and(f64::is_finite) {
                            known_axes.push((axis, feature));
                        } else {
                            unknown_axes.push((axis, feature));
                        }
                    }
                    ui.collapsing(
                        format!(
                            "Appraisal inputs ({}/{} known)",
                            known_axes.len(),
                            contract.inputs.len()
                        ),
                        |ui| {
                            if known_axes.is_empty() {
                                ui.weak("All appraisal inputs are unknown on this view.");
                            } else {
                                for (axis, feature) in &known_axes {
                                    let value = feature
                                        .and_then(|f| f.value)
                                        .filter(|v| v.is_finite())
                                        .map_or_else(
                                            || "untested · k=0".into(),
                                            |v| {
                                                if v.abs() < 1e-6_f64 {
                                                    "0.00 · k=1 (checked neutral)".into()
                                                } else {
                                                    format!("{v:+.3} · k=1")
                                                }
                                            },
                                        );
                                    ui.collapsing(format!("{}   {value}", title(&axis.id)), |ui| {
                                        ui.weak(&axis.meaning);
                                        if let Some(feature) = feature {
                                            if !feature.interpretation.trim().is_empty() {
                                                document::message_markdown(
                                                    ui,
                                                    &feature.interpretation,
                                                );
                                            }
                                            for reference in &feature.evidence {
                                                if ui
                                                    .small_button(excerpt(reference, 55))
                                                    .on_hover_text(reference)
                                                    .clicked()
                                                {
                                                    self.open_resource(ui.ctx(), reference.clone());
                                                }
                                            }
                                        }
                                    });
                                }
                            }
                            if !unknown_axes.is_empty() {
                                ui.add_space(4.0_f32);
                                let unk_label = format!(
                                    "{} unknown {}",
                                    unknown_axes.len(),
                                    if unknown_axes.len() == 1 {
                                        "input"
                                    } else {
                                        "inputs"
                                    }
                                );
                                ui.collapsing(unk_label, |ui| {
                                    for (axis, feature) in &unknown_axes {
                                        ui.collapsing(
                                            format!("{}   untested · k=0", title(&axis.id)),
                                            |ui| {
                                                ui.weak(&axis.meaning);
                                                if let Some(feature) = feature {
                                                    if !feature.interpretation.trim().is_empty() {
                                                        ui.add(
                                                            egui::Label::new(
                                                                &feature.interpretation,
                                                            )
                                                            .wrap(),
                                                        );
                                                    }
                                                    for reference in &feature.evidence {
                                                        if ui
                                                            .small_button(excerpt(reference, 55))
                                                            .on_hover_text(reference)
                                                            .clicked()
                                                        {
                                                            self.open_resource(
                                                                ui.ctx(),
                                                                reference.clone(),
                                                            );
                                                        }
                                                    }
                                                }
                                            },
                                        );
                                    }
                                });
                            }
                        },
                    );
                });

                if let (Some(action), Some(latest)) = (stance_action, latest_stance) {
                    match action {
                        StanceAction::TracePaths => {
                            self.character_paths
                                .open(ui.ctx(), &self.root, &latest.decision);
                        }
                        StanceAction::InspectDecision => {
                            self.open_resource(ui.ctx(), latest.response_ref.clone());
                        }
                        StanceAction::SyncCompass(target_view) => {
                            self.character_input = target_view;
                            let manual_id = egui::Id::new((
                                "character-input-manual",
                                &self.root,
                                &self.persona,
                                &self.work,
                            ));
                            ui.data_mut(|d| d.insert_temp(manual_id, target_view));
                            ui.ctx().request_repaint();
                        }
                    }
                }
                if let Some(action) = causal_action {
                    match action {
                        CausalStripAction::JumpWhatIf => {
                            self.character_tab = 5;
                        }
                        CausalStripAction::JumpCathedral => {
                            self.character_tab = 1;
                        }
                        CausalStripAction::TraceDecision => {
                            if let Some(latest) = latest_stance {
                                self.character_paths
                                    .open(ui.ctx(), &self.root, &latest.decision);
                            }
                        }
                        CausalStripAction::InspectDecision(r) => {
                            if !r.is_empty() {
                                self.open_resource(ui.ctx(), r);
                            }
                        }
                        CausalStripAction::FocusAxis(_) => {}
                    }
                }
                ui.add_space(14.0_f32);
            },
        );
    }

    fn output_bars_grid(
        &self,
        ui: &mut Ui,
        evaluation: &Evaluation,
        contract: &FeatureContract,
        selected_axis: Option<&str>,
    ) -> Option<String> {
        let p = theme::palette(ui);
        let dark = p.dark;
        let color = p.ink(self.color(&self.persona));
        let neg_color = p.ink(theme::ACCENT);
        let accent_ink = p.ink(theme::ACCENT);
        let mut clicked_axis: Option<String> = None;
        let mut paint_one = |ui: &mut Ui, axis: &ai_personas::persona_model::Axis| {
            let Some(output) = evaluation.outputs.get(&axis.id) else {
                return;
            };
            let is_selected = selected_axis == Some(axis.id.as_str());
            let ink = if output.value >= 0.0_f64 {
                color
            } else {
                neg_color
            };
            let row_w = ui.available_width().clamp(196.0_f32, 318.0_f32);
            let label_w = 94.0_f32;
            let val_w = 48.0_f32;
            let gap = 6.0_f32;
            let bar_w = (row_w - label_w - val_w - gap * 2.0_f32 - 8.0_f32).clamp(44.0_f32, 152.0_f32);
            let total_w = label_w + gap + bar_w + gap + val_w;
            let row_frame = egui::Frame::new()
                .fill(if is_selected {
                    p.panel
                        .lerp_to_gamma(accent_ink, if dark { 0.14_f32 } else { 0.08_f32 })
                } else {
                    Color32::TRANSPARENT
                })
                .stroke(if is_selected {
                    Stroke::new(0.9_f32, accent_ink.gamma_multiply(0.55_f32))
                } else {
                    Stroke::NONE
                })
                .corner_radius(5)
                .inner_margin(egui::Margin::symmetric(4, 1));
            let row_resp = row_frame
                .show(ui, |ui| {
                    ui.allocate_ui_with_layout(
                        egui::vec2(total_w, 20.0_f32),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            ui.allocate_ui_with_layout(
                                egui::vec2(label_w, 20.0_f32),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.set_max_width(label_w);
                                    let lbl = if is_selected {
                                        design::semibold(title(&axis.id), 12.0_f32).color(accent_ink)
                                    } else {
                                        RichText::new(title(&axis.id))
                                            .size(12.0_f32)
                                            .color(p.text)
                                    };
                                    ui.add(egui::Label::new(lbl).truncate().selectable(false));
                                },
                            );
                            let (bar_slot, _) = ui.allocate_exact_size(
                                egui::vec2(bar_w, 14.0_f32),
                                egui::Sense::hover(),
                            );
                            let bar_rect = egui::Rect::from_center_size(
                                bar_slot.center(),
                                egui::vec2(bar_w, 7.0_f32),
                            );
                            let midpoint = bar_rect.center().x;
                            let clamped_v = (output.value as f32).clamp(-1.0_f32, 1.0_f32);
                            let end = midpoint + clamped_v * (bar_rect.width() * 0.5_f32);
                            let painter = ui.painter();
                            let track_fill = if dark {
                                p.field
                            } else {
                                p.field.lerp_to_gamma(p.border, 0.24_f32)
                            };
                            painter.rect_filled(bar_rect, 3, track_fill);
                            painter.rect_stroke(
                                bar_rect,
                                3,
                                Stroke::new(
                                    if dark { 0.80_f32 } else { 0.95_f32 },
                                    if dark {
                                        p.border
                                    } else {
                                        p.border.lerp_to_gamma(p.muted, 0.58_f32)
                                    },
                                ),
                                egui::StrokeKind::Inside,
                            );
                            if (end - midpoint).abs() >= 1.0_f32 {
                                painter.rect_filled(
                                    egui::Rect::from_min_max(
                                        egui::pos2(midpoint.min(end), bar_rect.top() + 1.0_f32),
                                        egui::pos2(midpoint.max(end), bar_rect.bottom() - 1.0_f32),
                                    ),
                                    2,
                                    ink,
                                );
                            }
                            painter.line_segment(
                                [
                                    egui::pos2(midpoint, bar_rect.top() - 1.5_f32),
                                    egui::pos2(midpoint, bar_rect.bottom() + 1.5_f32),
                                ],
                                Stroke::new(1.0_f32, p.muted.gamma_multiply(0.80_f32)),
                            );
                            ui.allocate_ui_with_layout(
                                egui::vec2(val_w, 20.0_f32),
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            design::mono_bold(
                                                format!("{:+.3}", output.value),
                                                11.5_f32,
                                            )
                                            .color(ink),
                                        )
                                        .wrap_mode(egui::TextWrapMode::Extend)
                                        .selectable(false),
                                    );
                                },
                            );
                        },
                    )
                })
                .response;
            let hit = ui
                .interact(
                    row_resp.rect,
                    ui.id().with(("forward-incl-row", axis.id.as_str())),
                    egui::Sense::click(),
                )
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            if hit.hovered() && !is_selected {
                ui.painter().rect_stroke(
                    row_resp.rect,
                    5,
                    Stroke::new(0.85_f32, ink.gamma_multiply(0.45_f32)),
                    egui::StrokeKind::Inside,
                );
            }
            if hit.clicked() {
                clicked_axis = Some(axis.id.clone());
            }
            if hit.hovered() {
                hit.on_hover_text(format!(
                    "{}\nOutput = tanh(bias + direct + interaction)\nBias {:+.4} · direct {:+.4} · interaction {:+.4}\nClick to inspect in Active Pathway Decomposition",
                    axis.meaning, output.bias, output.direct, output.interaction
                ));
            }
            ui.add_space(2.0_f32);
        };
        let avail_w = ui.available_width();
        let cols_n = if avail_w >= 840.0_f32 {
            3usize
        } else if avail_w >= 520.0_f32 {
            2usize
        } else {
            1usize
        };
        if cols_n > 1 {
            let per_col = contract.outputs.len().div_ceil(cols_n);
            ui.scope(|ui| {
                ui.spacing_mut().item_spacing.x = 18.0_f32;
                ui.columns(cols_n, |cols| {
                    for (col_idx, col_ui) in cols.iter_mut().enumerate() {
                        let start = col_idx * per_col;
                        let end = (start + per_col).min(contract.outputs.len());
                        if start < end {
                            for axis in &contract.outputs[start..end] {
                                paint_one(col_ui, axis);
                            }
                        }
                    }
                });
            });
        } else {
            for axis in &contract.outputs {
                paint_one(ui, axis);
            }
        }
        clicked_axis
    }
}
