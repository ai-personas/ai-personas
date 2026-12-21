use super::super::*;
use super::{output_meaning, paint_arc, tip_badge};
use ai_personas::persona_model::Evaluation;

const VAD_VALENCE_NEG: Color32 = Color32::from_rgb(122, 134, 214);
const VAD_VALENCE_POS: Color32 = Color32::from_rgb(232, 178, 86);
const VAD_AROUSAL_NEG: Color32 = Color32::from_rgb(92, 192, 186);
const VAD_AROUSAL_POS: Color32 = Color32::from_rgb(236, 124, 114);
const VAD_DOMINANCE_NEG: Color32 = Color32::from_rgb(168, 136, 224);
const VAD_DOMINANCE_POS: Color32 = Color32::from_rgb(102, 168, 236);
pub(super) const VAD_WARM_ROSE: Color32 = Color32::from_rgb(226, 122, 134);

pub(super) fn vad_semantic_hue(key: &str, value: f64) -> Color32 {
    match (key, value >= 0.0_f64) {
        ("valence", true) => VAD_VALENCE_POS,
        ("valence", false) => VAD_VALENCE_NEG,
        ("arousal", true) => VAD_AROUSAL_POS,
        ("arousal", false) => VAD_AROUSAL_NEG,
        ("dominance", true) => VAD_DOMINANCE_POS,
        ("dominance", false) => VAD_DOMINANCE_NEG,
        (_, true) => TEAL,
        (_, false) => theme::ACCENT,
    }
}

fn vad_micro_label(key: &str, value: f64) -> &'static str {
    match key {
        "valence" => {
            if value >= 0.45_f64 {
                "Pleasant"
            } else if value >= 0.12_f64 {
                "Warm +"
            } else if value <= -0.45_f64 {
                "Strained"
            } else if value <= -0.12_f64 {
                "Guarded −"
            } else {
                "Balanced"
            }
        }
        "arousal" => {
            if value >= 0.45_f64 {
                "Charged"
            } else if value >= 0.12_f64 {
                "Alert"
            } else if value <= -0.45_f64 {
                "Still"
            } else if value <= -0.12_f64 {
                "Calm"
            } else {
                "Steady"
            }
        }
        "dominance" => {
            if value >= 0.45_f64 {
                "Commanding"
            } else if value >= 0.12_f64 {
                "Assured"
            } else if value <= -0.45_f64 {
                "Yielding"
            } else if value <= -0.12_f64 {
                "Deferent"
            } else {
                "Neutral"
            }
        }
        _ => "Neutral",
    }
}

struct VadSlot<'a> {
    key: &'static str,
    label: &'static str,
    low: &'static str,
    high: &'static str,
    value: Option<f64>,
    coupled_flag: Option<bool>,
    coupled_outputs: Vec<&'a str>,
    interpretation: Option<&'a str>,
}

fn paint_vad_dial_tile(ui: &mut Ui, slot: &VadSlot<'_>, compact: bool, p: theme::Palette) {
    let dark = p.dark;
    let tile_w = ui.available_width().max(84.0_f32);
    let tile_h = if compact { 78.0_f32 } else { 104.0_f32 };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(tile_w, tile_h), egui::Sense::hover());
    let painter = ui.painter_at(rect);

    let val_ink = slot
        .value
        .map(|v| p.ink(vad_semantic_hue(slot.key, v)))
        .unwrap_or(p.muted);

    // Recessed chronometer instrument well
    painter.rect_filled(rect, 7, if dark { p.plinth } else { p.field });
    let border_col = if resp.hovered() && slot.value.is_some() {
        val_ink.gamma_multiply(0.55_f32)
    } else {
        p.border.gamma_multiply(if dark { 0.85_f32 } else { 0.90_f32 })
    };
    painter.rect_stroke(
        rect,
        7,
        Stroke::new(1.0_f32, border_col),
        egui::StrokeKind::Inside,
    );
    painter.line_segment(
        [
            egui::pos2(rect.left() + 6.0_f32, rect.top() + 1.0_f32),
            egui::pos2(rect.right() - 6.0_f32, rect.top() + 1.0_f32),
        ],
        Stroke::new(1.0_f32, p.specular),
    );

    // Top-left axis label & top-right synaptic coupling micro-tag
    let header_y = rect.top() + if compact { 9.5_f32 } else { 12.5_f32 };
    let header_label = if tile_w < 126.0_f32 {
        match slot.key {
            "valence" => "Val",
            "arousal" => "Aro",
            "dominance" => "Dom",
            _ => slot.label,
        }
    } else {
        slot.label
    };
    painter.text(
        egui::pos2(rect.left() + 8.0_f32, header_y),
        egui::Align2::LEFT_CENTER,
        header_label,
        FontId::proportional(10.5_f32),
        if slot.value.is_some() { p.text } else { p.muted },
    );
    if let Some(coupled) = slot.coupled_flag {
        let (tag_text, tag_color) = if coupled {
            let txt = match slot.coupled_outputs.len() {
                0 => "wired".to_owned(),
                1 => "→ 1 axis".to_owned(),
                n => format!("→ {n} axes"),
            };
            (txt, p.ink(TEAL))
        } else {
            ("unwired".to_owned(), p.muted)
        };
        painter.text(
            egui::pos2(rect.right() - 7.0_f32, header_y),
            egui::Align2::RIGHT_CENTER,
            tag_text,
            FontId::monospace(9.0_f32),
            tag_color,
        );
    }

    // 220° calibrated bipolar arc (-200° to +20°, 0.0 at -90° = 12 o'clock)
    let center = egui::pos2(
        rect.center().x,
        rect.top() + if compact { 45.5_f32 } else { 59.5_f32 },
    );
    let radius = if compact {
        21.5_f32.min((rect.width() * 0.34_f32).max(18.0_f32))
    } else {
        27.0_f32.min((rect.width() * 0.35_f32).max(20.0_f32))
    };
    let readout_size = if compact { 11.5_f32 } else { 13.0_f32 };
    let micro_size = if compact { 9.5_f32 } else { 10.0_f32 };
    let micro_y = rect.bottom() - if compact { 9.0_f32 } else { 13.0_f32 };
    let start_rad = (-200.0_f32).to_radians();
    let end_rad = (20.0_f32).to_radians();
    let zero_rad = (-90.0_f32).to_radians();

    // Recessed background track arc
    let track_color = if dark {
        p.border.gamma_multiply(0.65_f32)
    } else {
        p.border.lerp_to_gamma(p.muted, 0.58_f32)
    };
    paint_arc(
        &painter,
        center,
        radius,
        start_rad,
        end_rad,
        Stroke::new(3.2_f32, track_color),
        28,
    );

    // Subtle calibration ticks at -1.0, -0.5, 0.0, +0.5, +1.0
    for step in [-1.0_f32, -0.5_f32, 0.0_f32, 0.5_f32, 1.0_f32] {
        let a = (-90.0_f32 + step * 110.0_f32).to_radians();
        let is_zero = step.abs() < 0.01_f32;
        let inner_r = radius - if is_zero { 4.5_f32 } else { 2.8_f32 };
        let outer_r = radius + if is_zero { 3.5_f32 } else { 2.2_f32 };
        let tick_col = if is_zero {
            p.muted.gamma_multiply(if dark { 0.85_f32 } else { 0.90_f32 })
        } else {
            p.muted.gamma_multiply(if dark { 0.38_f32 } else { 0.72_f32 })
        };
        painter.line_segment(
            [
                center + egui::vec2(a.cos() * inner_r, a.sin() * inner_r),
                center + egui::vec2(a.cos() * outer_r, a.sin() * outer_r),
            ],
            Stroke::new(if is_zero { 1.2_f32 } else { 0.8_f32 }, tick_col),
        );
    }

    if let Some(value) = slot.value {
        let clamped = value.clamp(-1.0_f64, 1.0_f64) as f32;
        let val_rad = (-90.0_f32 + clamped * 110.0_f32).to_radians();

        // Swept luminous glow arc + crisp core arc from 12 o'clock (0.0) to value
        if clamped.abs() > 0.015_f32 {
            paint_arc(
                &painter,
                center,
                radius,
                zero_rad,
                val_rad,
                Stroke::new(6.2_f32, val_ink.gamma_multiply(if dark { 0.24_f32 } else { 0.18_f32 })),
                20,
            );
            paint_arc(
                &painter,
                center,
                radius,
                zero_rad,
                val_rad,
                Stroke::new(3.0_f32, val_ink),
                20,
            );
        }

        // Glowing pointer orb at calibrated tip
        let tip = center + egui::vec2(val_rad.cos() * radius, val_rad.sin() * radius);
        painter.circle_filled(
            tip,
            5.8_f32,
            val_ink.gamma_multiply(if dark { 0.28_f32 } else { 0.22_f32 }),
        );
        painter.circle_filled(tip, 3.2_f32, val_ink);
        painter.circle_filled(
            tip,
            1.3_f32,
            if dark {
                Color32::from_rgb(248, 247, 240)
            } else {
                p.panel
            },
        );

        // Center monospace readout & qualitative micro-label
        painter.text(
            egui::pos2(center.x, center.y - 0.5_f32),
            egui::Align2::CENTER_CENTER,
            format!("{value:+.2}"),
            FontId::monospace(readout_size),
            val_ink,
        );
        painter.text(
            egui::pos2(center.x, micro_y),
            egui::Align2::CENTER_CENTER,
            vad_micro_label(slot.key, value),
            FontId::proportional(micro_size),
            p.muted,
        );

        // Precision hover tooltip
        let mut tip_lines = vec![format!(
            "{}: {:+.3} ({} −1 … +1 {})",
            slot.label, value, slot.low, slot.high
        )];
        match slot.coupled_flag {
            Some(true) => {
                if slot.coupled_outputs.is_empty() {
                    tip_lines.push("Synaptic coupling: coupled in active model".to_owned());
                } else {
                    let outs: Vec<String> = slot.coupled_outputs.iter().map(|a| title(a)).collect();
                    tip_lines.push(format!("Couples → {}", outs.join(", ")));
                }
            }
            Some(false) => {
                tip_lines.push("Synaptic coupling: uncoupled in active model".to_owned());
            }
            None => {}
        }
        if let Some(interp) = slot.interpretation {
            tip_lines.push(interp.to_owned());
        }
        resp.on_hover_text(tip_lines.join("\n"));
    } else {
        // Unrecorded axis: quiet empty chronometer slot, zero fabricated value
        painter.text(
            egui::pos2(center.x, center.y - 0.5_f32),
            egui::Align2::CENTER_CENTER,
            "−",
            FontId::monospace(readout_size),
            p.muted,
        );
        painter.text(
            egui::pos2(center.x, micro_y),
            egui::Align2::CENTER_CENTER,
            "Unrecorded",
            FontId::proportional(micro_size),
            p.muted,
        );
        resp.on_hover_text(format!(
            "{}: no recorded value on this appraisal ({} −1 … +1 {})",
            slot.label, slot.low, slot.high
        ));
    }
}

pub(super) fn estimate_vad_meter_height(
    evaluation: &Evaluation,
    character_state: Option<&Value>,
    is_what_if: bool,
    compact: bool,
) -> f32 {
    const KEYS: [&str; 3] = ["valence", "arousal", "dominance"];
    let affect = character_state
        .and_then(|st| st.get("modeled_affect"))
        .and_then(Value::as_object);
    let mut any_active = false;
    let mut coupled_outputs: BTreeSet<&str> = BTreeSet::new();
    for key in KEYS {
        let entry = affect.and_then(|obj| obj.get(key));
        let eval_val = evaluation
            .appraisal
            .features
            .get(key)
            .and_then(|f| f.value)
            .filter(|v| v.is_finite());
        let state_val = entry
            .and_then(|e| e.get("value"))
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite());
        let active = if is_what_if {
            eval_val.is_some()
        } else {
            state_val.or(eval_val).is_some()
        };
        if active {
            any_active = true;
            if let Some(arr) = entry
                .and_then(|e| e.get("coupled_outputs"))
                .and_then(Value::as_array)
            {
                for axis in arr.iter().filter_map(Value::as_str) {
                    coupled_outputs.insert(axis);
                }
            }
        }
    }
    if !any_active {
        return if compact { 58.0_f32 } else { 62.0_f32 };
    }
    let coupled_h = match coupled_outputs.len() {
        0 => 0.0_f32,
        1..=2 => 26.0_f32,
        _ => 51.0_f32,
    };
    // Card inner_margin.y + header (16) + gap (4) + dial tiles (78 compact / 104 spacious)
    (if compact { 108.0_f32 } else { 138.0_f32 }) + coupled_h
}

fn vad_wired_in_model(
    model: &ai_personas::persona_model::ModelPackage,
    contract: &FeatureContract,
) -> [bool; 3] {
    const KEYS: [&str; 3] = ["valence", "arousal", "dominance"];
    let n_out = contract.outputs.len();
    let mut wired_hidden: BTreeSet<usize> = BTreeSet::new();
    for param in &model.parameters {
        if param.tensor == Tensor::Output
            && param.value != 0.0_f64
            && param.value.is_finite()
            && param.row < n_out
        {
            wired_hidden.insert(param.column);
        }
    }
    let key_indices: [Option<usize>; 3] = std::array::from_fn(|k| {
        contract.inputs.iter().position(|ax| ax.id == KEYS[k])
    });
    let mut wired = [false; 3];
    for param in &model.parameters {
        if param.value == 0.0_f64 || !param.value.is_finite() {
            continue;
        }
        let in_idx = param.column / 2;
        let reaches_output = match param.tensor {
            Tensor::Direct => param.row < n_out,
            Tensor::Hidden => wired_hidden.contains(&param.row),
            _ => false,
        };
        if !reaches_output {
            continue;
        }
        for (slot_idx, key_idx) in key_indices.iter().enumerate() {
            if *key_idx == Some(in_idx) {
                wired[slot_idx] = true;
            }
        }
    }
    wired
}

/// Compact 3-dial VAD Tri-Meter for the Persistent Left Mind Stage.
/// Renders bipolar chronometer dials strictly from real finite values (from recorded
/// evaluation / modeled_affect or explicit live What-If VAD inputs) — ZERO fake `0.0` defaults!
pub(super) fn show_mind_stage_vad_meter(
    ui: &mut Ui,
    evaluation: &Evaluation,
    character_state: Option<&Value>,
    contract: &FeatureContract,
    model_epoch: (&ai_personas::persona_model::ModelPackage, u64),
    is_what_if: bool,
    compact: bool,
) {
    const VAD_AXES: [(&str, &str, &str, &str); 3] = [
        ("valence", "Valence", "Unpleasant", "Pleasant"),
        ("arousal", "Arousal", "Low activation", "High activation"),
        ("dominance", "Dominance", "Low control", "High control"),
    ];
    let p = theme::palette(ui);
    let (model, epoch) = model_epoch;
    let wired = vad_wired_in_model(model, contract);
    let affect = character_state
        .and_then(|st| st.get("modeled_affect"))
        .and_then(Value::as_object);
    let slots: Vec<VadSlot<'_>> = VAD_AXES
        .iter()
        .enumerate()
        .map(|(idx, &(key, label, low, high))| {
            let entry = affect.and_then(|obj| obj.get(key));
            let eval_val = evaluation
                .appraisal
                .features
                .get(key)
                .and_then(|f| f.value)
                .filter(|v| v.is_finite());
            let state_val = entry
                .and_then(|e| e.get("value"))
                .and_then(Value::as_f64)
                .filter(|v| v.is_finite());
            let value = if is_what_if {
                eval_val
            } else {
                state_val.or(eval_val)
            };
            let coupled_flag = entry
                .and_then(|e| e.get("network_coupled"))
                .and_then(Value::as_bool)
                .or(Some(wired[idx]));
            let coupled_outputs = entry
                .and_then(|e| e.get("coupled_outputs"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let interpretation = if is_what_if {
                None
            } else {
                entry
                    .and_then(|e| e.get("interpretation"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            };
            VadSlot {
                key,
                label,
                low,
                high,
                value,
                coupled_flag,
                coupled_outputs,
                interpretation,
            }
        })
        .collect();

    if slots.iter().all(|s| s.value.is_none()) {
        card(ui)
            .inner_margin(egui::Margin::symmetric(10, if compact { 5 } else { 6 }))
            .show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 4.0_f32;
                ui.scope(|ui| {
                    ui.spacing_mut().interact_size.y = 16.0_f32;
                    ui.horizontal(|ui| {
                        eyebrow(ui, "Modeled affect · VAD");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                RichText::new(if is_what_if {
                                    "0/3 preview · k=0"
                                } else {
                                    "0/3 untested · k=0"
                                })
                                .monospace()
                                .size(9.5_f32)
                                .color(p.muted),
                            );
                        });
                    });
                });
                ui.columns(3, |cols| {
                    for (idx, slot) in slots.iter().enumerate() {
                        let col_ui = &mut cols[idx];
                        let w = col_ui.available_width().max(64.0_f32);
                        let (r, resp) =
                            col_ui.allocate_exact_size(egui::vec2(w, 28.0_f32), egui::Sense::hover());
                        let painter = col_ui.painter_at(r);
                        painter.rect(
                            r,
                            5.0_f32,
                            if p.dark { p.plinth } else { p.field },
                            Stroke::new(0.85_f32, p.border),
                            egui::StrokeKind::Inside,
                        );
                        let dot_c = egui::pos2(r.left() + 9.0_f32, r.top() + 9.5_f32);
                        widgets::paint_dashed_circle(
                            &painter,
                            dot_c,
                            3.0_f32,
                            Stroke::new(0.95_f32, p.muted.gamma_multiply(0.80_f32)),
                            6,
                        );
                        painter.text(
                            egui::pos2(r.left() + 16.0_f32, r.top() + 9.5_f32),
                            egui::Align2::LEFT_CENTER,
                            slot.label,
                            FontId::proportional(10.0_f32),
                            p.ink_on(p.muted, if p.dark { p.plinth } else { p.field }),
                        );
                        painter.text(
                            egui::pos2(r.center().x, r.bottom() - 7.5_f32),
                            egui::Align2::CENTER_CENTER,
                            "k=0",
                            FontId::monospace(9.5_f32),
                            p.muted,
                        );
                        resp.on_hover_text(format!(
                            "{} ({} ↔ {})\nUntested Ignorance (0.00 · k=0) — no finite affective reading on this view.",
                            slot.label, slot.low, slot.high
                        ));
                    }
                });
            });
        return;
    }

    card(ui)
        .inner_margin(egui::Margin::symmetric(10, if compact { 5 } else { 7 }))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 3.0_f32;
            let recorded = slots.iter().filter(|s| s.value.is_some()).count();
            let wired_active = slots
                .iter()
                .enumerate()
                .filter(|(idx, s)| {
                    s.value.is_some()
                        && (wired[*idx]
                            || s.coupled_flag == Some(true)
                            || !s.coupled_outputs.is_empty())
                })
                .count();
            let ep_lbl = if epoch > 0 {
                format!("E{epoch}")
            } else if model.predecessor.is_none() {
                "E1".to_owned()
            } else {
                "model".to_owned()
            };
            let (status_text, status_color, status_tip) = if wired_active == 0 {
                let text = if is_what_if {
                    format!("{recorded}/3 preview · unwired in {ep_lbl}")
                } else {
                    format!("{recorded}/3 recorded · unwired in {ep_lbl}")
                };
                let tip = format!(
                    "Valence, Arousal, and Dominance values are present, but {ep_lbl} has zero outgoing weights from VAD inputs into behavioral inclinations."
                );
                (text, p.ink(p.amber), Some(tip))
            } else if wired_active < recorded {
                let text = if is_what_if {
                    format!("{recorded}/3 set · {wired_active} wired")
                } else {
                    format!("{recorded}/3 recorded · {wired_active} wired")
                };
                let tip = format!(
                    "{wired_active} of {recorded} present VAD channels have nonzero outgoing weights in {ep_lbl}."
                );
                (text, p.muted, Some(tip))
            } else {
                (format!("{recorded}/3 active"), p.muted, None)
            };
            let heading = if is_what_if {
                "What-If affect (VAD)"
            } else {
                "Recorded affect (VAD)"
            };
            ui.scope(|ui| {
                ui.spacing_mut().interact_size.y = 16.0_f32;
                let paint_status = |ui: &mut Ui| {
                    let resp = ui.label(
                        RichText::new(status_text.as_str())
                            .monospace()
                            .size(9.5_f32)
                            .color(status_color),
                    );
                    if let Some(tip) = status_tip.as_deref() {
                        resp.on_hover_text(tip);
                    }
                };
                if ui.available_width() >= 348.0_f32 {
                    ui.horizontal(|ui| {
                        eyebrow(ui, heading);
                        ui.add_space(8.0_f32);
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            paint_status(ui);
                        });
                    });
                } else {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(8.0_f32, 2.0_f32);
                        eyebrow(ui, heading);
                        paint_status(ui);
                    });
                }
            });
            ui.add_space(if compact { 1.0_f32 } else { 2.0_f32 });
            if ui.available_width() >= 260.0_f32 {
                ui.scope(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0_f32;
                    ui.columns(3, |cols| {
                        for (idx, slot) in slots.iter().enumerate() {
                            paint_vad_dial_tile(&mut cols[idx], slot, compact, p);
                        }
                    });
                });
            } else {
                for slot in &slots {
                    let Some(value) = slot.value else {
                        continue;
                    };
                    let val_ink = p.ink(vad_semantic_hue(slot.key, value));
                    ui.horizontal(|ui| {
                        ui.label(design::semibold(slot.label, theme::SMALL_TEXT).color(p.text));
                        ui.label(design::mono_bold(format!("{value:+.2}"), 11.5_f32).color(val_ink));
                        ui.small(vad_micro_label(slot.key, value));
                    });
                }
            }
            let coupled: Vec<&str> = slots
                .iter()
                .filter(|s| s.value.is_some())
                .flat_map(|s| s.coupled_outputs.iter().copied())
                .collect();
            if !coupled.is_empty() {
                let mut seen = BTreeSet::new();
                ui.add_space(1.0_f32);
                ui.scope(|ui| {
                    ui.spacing_mut().interact_size.y = 22.0_f32;
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(4.0_f32, 3.0_f32);
                        ui.label(
                            RichText::new("Couples →")
                                .size(10.5_f32)
                                .color(p.muted),
                        );
                        for out_axis in coupled {
                            if seen.insert(out_axis) {
                                tip_badge(
                                    ui,
                                    &title(out_axis),
                                    PURPLE,
                                    output_meaning(contract, out_axis),
                                );
                            }
                        }
                    });
                });
            }
        });
}

/// Signature interactive 2D Valence × Arousal Circumplex Pad for `What-If Synth`.
/// Dragging the glowing orb updates both `valence` (X) and `arousal` (Y) channels live,
/// with honest model-coupling telemetry reflecting actual V/A outgoing weights.
pub(super) fn render_affective_circumplex_pad(
    ui: &mut Ui,
    values: &mut BTreeMap<String, f64>,
    persona_hue: Color32,
    va_coupled_outputs: &[String],
    epoch: u64,
) -> bool {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let mut changed = false;
    let va_coupled = !va_coupled_outputs.is_empty();

    let v_opt = values.get("valence").copied().filter(|v| v.is_finite());
    let a_opt = values.get("arousal").copied().filter(|v| v.is_finite());
    let d_opt = values.get("dominance").copied().filter(|v| v.is_finite());
    let active = v_opt.is_some() || a_opt.is_some();
    let v_cur = v_opt.unwrap_or(0.0_f64).clamp(-1.0_f64, 1.0_f64) as f32;
    let a_cur = a_opt.unwrap_or(0.0_f64).clamp(-1.0_f64, 1.0_f64) as f32;

    let (quad_name, quad_tone) = if !active {
        ("Unset · baseline", p.muted)
    } else if v_cur.abs() < 0.04_f32 && a_cur.abs() < 0.04_f32 {
        ("Checked Neutral · k=1", TEAL)
    } else if v_cur >= 0.0_f32 && a_cur >= 0.0_f32 {
        ("Energized / Bright", VAD_VALENCE_POS)
    } else if v_cur >= 0.0_f32 && a_cur < 0.0_f32 {
        ("Calm / Reflective", VAD_AROUSAL_NEG)
    } else if v_cur < 0.0_f32 && a_cur >= 0.0_f32 {
        ("Tense / Guarded", VAD_AROUSAL_POS)
    } else {
        ("Low / Settled", VAD_VALENCE_NEG)
    };

    let draw_pad = |ui: &mut Ui, values: &mut BTreeMap<String, f64>, changed: &mut bool| {
        let pad_w = 192.0_f32.min(ui.available_width().max(156.0_f32));
        let pad_h = 196.0_f32;
        let (rect, resp) =
            ui.allocate_exact_size(egui::vec2(pad_w, pad_h), egui::Sense::click_and_drag());
        let is_dragged = resp.dragged();
        let resp = resp.on_hover_cursor(if is_dragged {
            egui::CursorIcon::Grabbing
        } else {
            egui::CursorIcon::Crosshair
        });

        // Dedicated top/bottom & side margin bands keep the orb (even at extreme (±1, ±1))
        // and its glow halo cleanly clear of all 4 corner quadrant labels and V±/A± end-caps.
        let top_band = 44.0_f32;
        let side_band = 26.0_f32;
        let half = ((pad_w - side_band * 2.0_f32)
            .min(pad_h - top_band * 2.0_f32)
            * 0.5_f32)
            .max(38.0_f32);
        let center = rect.center();
        let inner = egui::Rect::from_center_size(center, egui::Vec2::splat(half * 2.0_f32));
        let shift_held = ui.input(|i| i.modifiers.shift);

        if resp.double_clicked() || resp.secondary_clicked() {
            if values.remove("valence").is_some() | values.remove("arousal").is_some() {
                *changed = true;
            }
        } else if resp.dragged() || resp.clicked() {
            if let Some(pos) = resp.interact_pointer_pos() {
                let raw_v = ((pos.x - center.x) / half).clamp(-1.0_f32, 1.0_f32);
                let raw_a = ((center.y - pos.y) / half).clamp(-1.0_f32, 1.0_f32);
                let snap = |raw: f32| -> f64 {
                    let s = if !shift_held && raw.abs() < 0.03_f32 {
                        0.0_f32
                    } else {
                        (raw * 100.0_f32).round() / 100.0_f32
                    };
                    f64::from(s)
                };
                let next_v = snap(raw_v);
                let next_a = snap(raw_a);
                let prev_v = values.get("valence").copied();
                let prev_a = values.get("arousal").copied();
                if prev_v.is_none_or(|pv| (pv - next_v).abs() > 1e-4_f64)
                    || prev_a.is_none_or(|pa| (pa - next_a).abs() > 1e-4_f64)
                {
                    values.insert("valence".into(), next_v);
                    values.insert("arousal".into(), next_a);
                    *changed = true;
                }
            }
        }

        let live_v = values.get("valence").copied().filter(|v| v.is_finite());
        let live_a = values.get("arousal").copied().filter(|v| v.is_finite());
        let live_active = live_v.is_some() || live_a.is_some();
        let lv = live_v.unwrap_or(0.0_f64).clamp(-1.0_f64, 1.0_f64) as f32;
        let la = live_a.unwrap_or(0.0_f64).clamp(-1.0_f64, 1.0_f64) as f32;
        let live_checked_neutral =
            live_active && lv.abs() < 0.04_f32 && la.abs() < 0.04_f32;
        let live_tone = if !live_active {
            persona_hue
        } else if live_checked_neutral {
            TEAL
        } else if lv >= 0.0_f32 && la >= 0.0_f32 {
            VAD_VALENCE_POS
        } else if lv >= 0.0_f32 && la < 0.0_f32 {
            VAD_AROUSAL_NEG
        } else if lv < 0.0_f32 && la >= 0.0_f32 {
            VAD_AROUSAL_POS
        } else {
            VAD_VALENCE_NEG
        };
        let orb_ink = p.ink(live_tone);

        let painter = ui.painter_at(rect);
        let well = if dark { p.plinth } else { p.field };
        let frame_stroke = if resp.dragged() || resp.has_focus() {
            Stroke::new(1.25_f32, orb_ink)
        } else if resp.hovered() {
            Stroke::new(1.0_f32, p.border.lerp_to_gamma(orb_ink, 0.40_f32))
        } else {
            Stroke::new(
                1.0_f32,
                if dark {
                    p.border
                } else {
                    p.border.lerp_to_gamma(p.muted, 0.58_f32)
                },
            )
        };
        painter.rect(rect, 8.0_f32, well, frame_stroke, egui::StrokeKind::Inside);

        // Subtle atmospheric quadrant tints + crisp 10.5pt Medium labels in dedicated outer bands
        let q_alpha = if dark { 0.085_f32 } else { 0.065_f32 };
        let plate = rect.shrink(3.0_f32);
        let label_font = FontId::new(10.5_f32, theme::font_medium());
        let line_step = 12.5_f32;
        let quadrants = [
            (
                egui::Rect::from_min_max(plate.min, center),
                VAD_AROUSAL_POS,
                "Tense",
                "Guarded",
                egui::pos2(rect.left() + 7.0_f32, rect.top() + 5.0_f32),
                egui::Align2::LEFT_TOP,
                true,
            ),
            (
                egui::Rect::from_min_max(
                    egui::pos2(center.x, plate.top()),
                    egui::pos2(plate.right(), center.y),
                ),
                VAD_VALENCE_POS,
                "Energized",
                "Bright",
                egui::pos2(rect.right() - 7.0_f32, rect.top() + 5.0_f32),
                egui::Align2::RIGHT_TOP,
                true,
            ),
            (
                egui::Rect::from_min_max(
                    egui::pos2(plate.left(), center.y),
                    egui::pos2(center.x, plate.bottom()),
                ),
                VAD_VALENCE_NEG,
                "Low",
                "Settled",
                egui::pos2(rect.left() + 7.0_f32, rect.bottom() - 5.0_f32),
                egui::Align2::LEFT_BOTTOM,
                false,
            ),
            (
                egui::Rect::from_min_max(center, plate.max),
                VAD_AROUSAL_NEG,
                "Calm",
                "Reflective",
                egui::pos2(rect.right() - 7.0_f32, rect.bottom() - 5.0_f32),
                egui::Align2::RIGHT_BOTTOM,
                false,
            ),
        ];
        for (q_rect, q_col, q_a, q_b, lbl_pos, align, is_top) in quadrants {
            painter.rect_filled(q_rect, 2.0_f32, p.ink(q_col).gamma_multiply(q_alpha));
            let is_cur_q = live_active
                && !live_checked_neutral
                && ((q_rect.left() >= center.x - 0.5_f32) == (lv >= 0.0_f32))
                && ((q_rect.top() < center.y - 0.5_f32) == (la >= 0.0_f32));
            let lbl_col = if is_cur_q {
                p.ink_on(q_col, well)
            } else {
                p.ink_on(p.muted, well)
            };
            if is_top {
                painter.text(lbl_pos, align, q_a, label_font.clone(), lbl_col);
                painter.text(
                    egui::pos2(lbl_pos.x, lbl_pos.y + line_step),
                    align,
                    q_b,
                    label_font.clone(),
                    lbl_col,
                );
            } else {
                painter.text(
                    egui::pos2(lbl_pos.x, lbl_pos.y - line_step),
                    align,
                    q_a,
                    label_font.clone(),
                    lbl_col,
                );
                painter.text(lbl_pos, align, q_b, label_font.clone(), lbl_col);
            }
        }

        // Calibrated circumplex rings & crosshair axes
        widgets::paint_dashed_circle(
            &painter,
            center,
            half * 0.5_f32,
            Stroke::new(
                0.75_f32,
                if dark {
                    p.hairline.gamma_multiply(0.90_f32)
                } else {
                    p.border.lerp_to_gamma(p.muted, 0.58_f32)
                },
            ),
            24,
        );
        painter.circle_stroke(
            center,
            half,
            Stroke::new(
                0.85_f32,
                if dark {
                    p.border.gamma_multiply(0.85_f32)
                } else {
                    p.border.lerp_to_gamma(p.muted, 0.58_f32)
                },
            ),
        );
        let axis_stroke = Stroke::new(
            0.9_f32,
            p.muted.gamma_multiply(if dark { 0.44_f32 } else { 0.72_f32 }),
        );
        painter.line_segment(
            [egui::pos2(inner.left(), center.y), egui::pos2(inner.right(), center.y)],
            axis_stroke,
        );
        painter.line_segment(
            [egui::pos2(center.x, inner.top()), egui::pos2(center.x, inner.bottom())],
            axis_stroke,
        );
        // Subtle crosshair axis end-caps (V− / V+ and A+ / A−)
        let cap_font = FontId::monospace(9.0_f32);
        let cap_col = p.ink_on(p.muted, well).gamma_multiply(0.88_f32);
        painter.text(
            egui::pos2(inner.left() - 4.0_f32, center.y),
            egui::Align2::RIGHT_CENTER,
            "V−",
            cap_font.clone(),
            cap_col,
        );
        painter.text(
            egui::pos2(inner.right() + 4.0_f32, center.y),
            egui::Align2::LEFT_CENTER,
            "V+",
            cap_font.clone(),
            cap_col,
        );
        painter.text(
            egui::pos2(center.x, inner.top() - 4.0_f32),
            egui::Align2::CENTER_BOTTOM,
            "A+",
            cap_font.clone(),
            cap_col,
        );
        painter.text(
            egui::pos2(center.x, inner.bottom() + 4.0_f32),
            egui::Align2::CENTER_TOP,
            "A−",
            cap_font,
            cap_col,
        );

        // Vernier half-step ticks along both axes
        let tick_stroke = Stroke::new(
            0.85_f32,
            p.muted.gamma_multiply(if dark { 0.55_f32 } else { 0.72_f32 }),
        );
        for frac in [-0.5_f32, 0.5_f32] {
            let tx = center.x + frac * half;
            let ty = center.y - frac * half;
            painter.line_segment(
                [egui::pos2(tx, center.y - 2.5_f32), egui::pos2(tx, center.y + 2.5_f32)],
                tick_stroke,
            );
            painter.line_segment(
                [egui::pos2(center.x - 2.5_f32, ty), egui::pos2(center.x + 2.5_f32, ty)],
                tick_stroke,
            );
        }

        // Glowing orb or hollow unset origin reticle
        if live_active {
            let orb = egui::pos2(center.x + lv * half, center.y - la * half);
            let proj_stroke = Stroke::new(0.85_f32, orb_ink.gamma_multiply(0.45_f32));
            painter.extend(egui::Shape::dashed_line(
                &[orb, egui::pos2(orb.x, center.y)],
                proj_stroke,
                2.5_f32,
                2.0_f32,
            ));
            painter.extend(egui::Shape::dashed_line(
                &[orb, egui::pos2(center.x, orb.y)],
                proj_stroke,
                2.5_f32,
                2.0_f32,
            ));
            let r_core = if resp.dragged() { 6.2_f32 } else { 5.4_f32 };
            painter.circle_filled(
                orb,
                r_core + 7.0_f32,
                orb_ink.gamma_multiply(if dark { 0.14_f32 } else { 0.10_f32 }),
            );
            painter.circle_filled(
                orb,
                r_core + 3.2_f32,
                orb_ink.gamma_multiply(if dark { 0.28_f32 } else { 0.20_f32 }),
            );
            painter.circle_filled(orb, r_core, orb_ink);
            painter.circle_stroke(
                orb,
                r_core,
                Stroke::new(
                    1.2_f32,
                    if dark {
                        Color32::from_rgb(252, 249, 242)
                    } else {
                        p.panel
                    },
                ),
            );
            painter.circle_filled(
                orb + egui::vec2(-1.4_f32, -1.4_f32),
                1.4_f32,
                Color32::from_rgba_unmultiplied(255, 255, 255, 210),
            );
        } else {
            painter.circle_filled(center, 4.5_f32, well);
            painter.circle_stroke(
                center,
                4.5_f32,
                Stroke::new(1.1_f32, p.muted.gamma_multiply(0.75_f32)),
            );
            painter.circle_filled(center, 1.5_f32, p.muted);
        }

        let tip = if live_active {
            if va_coupled {
                format!(
                    "Valence {lv:+.2} · Arousal {la:+.2}\nCoupled → {}\nDrag to morph coupled compass axes, VAD meter & Sigil live · double-click to clear",
                    va_coupled_outputs.join(", ")
                )
            } else {
                format!(
                    "Valence {lv:+.2} · Arousal {la:+.2}\nUncoupled in this model · previewing VAD meter & Sigil only\nDouble-click to clear"
                )
            }
        } else if va_coupled {
            format!(
                "Affective Circumplex (Valence × Arousal)\nCoupled → {}\nClick or drag anywhere to set Valence & Arousal live",
                va_coupled_outputs.join(", ")
            )
        } else {
            "Affective Circumplex (Valence × Arousal)\nUncoupled in this model · click or drag to preview VAD meter & Sigil"
                .to_owned()
        };
        resp.on_hover_text(tip);
    };

    let draw_telemetry = |ui: &mut Ui, values: &mut BTreeMap<String, f64>, changed: &mut bool| {
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 4.0_f32;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
                eyebrow(ui, "Affective circumplex · V × A");
                design::pill_tag(ui, quad_name, quad_tone, false, active);
                if va_coupled {
                    let coupled_summary = if va_coupled_outputs.len() <= 3 {
                        format!("Coupled → {}", va_coupled_outputs.join(", "))
                    } else {
                        format!(
                            "Coupled → {}, {} +{}",
                            va_coupled_outputs[0],
                            va_coupled_outputs[1],
                            va_coupled_outputs.len() - 2
                        )
                    };
                    design::pill_tag(ui, &coupled_summary, TEAL, false, true).on_hover_text(
                        format!(
                            "Active Valence/Arousal outgoing weights couple into:\n{}",
                            va_coupled_outputs.join(", ")
                        ),
                    );
                } else {
                    let ep_lbl = if epoch > 0 {
                        format!("E{epoch}")
                    } else {
                        "model".to_owned()
                    };
                    design::pill_tag(
                        ui,
                        &format!("Uncoupled in {ep_lbl} · previewing VAD only"),
                        p.amber,
                        false,
                        false,
                    )
                    .on_hover_text(
                        "This model has zero active outgoing weights from Valence or Arousal.\nDragging updates the VAD Tri-Meter & Sigil preview without shifting the 12-Axis Compass.",
                    );
                }
            });
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(10.0_f32, 3.0_f32);
                let fmt_axis = |ui: &mut Ui, label: &str, key: &str, opt: Option<f64>| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 4.0_f32;
                        ui.label(RichText::new(label).size(11.5_f32).color(p.muted));
                        match opt {
                            Some(val) => {
                                let col = p.ink(vad_semantic_hue(key, val));
                                ui.label(design::mono_bold(format!("{val:+.2}"), 11.5_f32).color(col));
                            }
                            None => {
                                ui.label(
                                    RichText::new("—")
                                        .monospace()
                                        .size(11.5_f32)
                                        .color(p.muted),
                                );
                            }
                        }
                    });
                };
                fmt_axis(ui, "Valence", "valence", v_opt);
                fmt_axis(ui, "Arousal", "arousal", a_opt);
                fmt_axis(ui, "Dominance", "dominance", d_opt);
            });
            ui.add_space(2.0_f32);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 4.0_f32);
                for &(label, v_val, a_val, tip) in &[
                    ("Calm / Reflective", 0.55_f64, -0.45_f64, "Positive valence, low arousal"),
                    ("Energized / Bright", 0.70_f64, 0.65_f64, "Positive valence, high arousal"),
                    ("Tense / Guarded", -0.60_f64, 0.75_f64, "Negative valence, high arousal"),
                    ("Low / Settled", -0.45_f64, -0.55_f64, "Negative valence, low arousal"),
                ] {
                    let is_match = v_opt.is_some_and(|v| (v - v_val).abs() < 0.02)
                        && a_opt.is_some_and(|a| (a - a_val).abs() < 0.02);
                    if ui
                        .add(egui::Button::selectable(is_match, label).small())
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(tip)
                        .clicked()
                    {
                        values.insert("valence".into(), v_val);
                        values.insert("arousal".into(), a_val);
                        *changed = true;
                    }
                }
                if active
                    && ui
                        .small_button("Clear V·A")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                {
                    values.remove("valence");
                    values.remove("arousal");
                    *changed = true;
                }
            });
            ui.add_space(2.0_f32);
            ui.add(
                egui::Label::new(
                    RichText::new(if va_coupled {
                        "Drag the glowing orb to sweep Valence & Arousal together — morphing coupled compass axes, VAD meter & Sigil live."
                    } else {
                        "Valence & Arousal have no outgoing weights in this model — dragging updates the VAD meter & Sigil preview live."
                    })
                    .size(11.0_f32)
                    .color(p.muted),
                )
                .wrap(),
            );
        });
    };

    card(ui)
        .inner_margin(egui::Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            if ui.available_width() >= 400.0_f32 {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0_f32;
                    draw_pad(ui, values, &mut changed);
                    draw_telemetry(ui, values, &mut changed);
                });
            } else {
                draw_pad(ui, values, &mut changed);
                ui.add_space(6.0_f32);
                draw_telemetry(ui, values, &mut changed);
            }
        });

    changed
}
