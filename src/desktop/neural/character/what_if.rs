use super::super::*;
use super::vad::{render_affective_circumplex_pad, vad_semantic_hue, VAD_WARM_ROSE};
use super::{scroll_or_inline, tip_badge, InputView};
use ai_personas::persona_model::{Appraisal, Evaluation};

#[derive(Clone, Default)]
pub(super) struct WhatIfSynthState {
    pub(super) values: BTreeMap<String, f64>,
    single_axis_mode: bool,
}

#[derive(Clone)]
pub(super) struct CachedWhatIfEval {
    numerical: String,
    model_id: String,
    prev_model_id: Option<String>,
    values: BTreeMap<String, f64>,
    pub(super) current: Result<Arc<Evaluation>, String>,
    comparison: Arc<Evaluation>,
    cmp_short: &'static str,
    cmp_full: &'static str,
}

fn what_if_values_eq(a: &BTreeMap<String, f64>, b: &BTreeMap<String, f64>) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .all(|((k1, v1), (k2, v2))| k1 == k2 && v1.to_bits() == v2.to_bits())
}

pub(super) fn resolve_what_if_eval(
    ui: &Ui,
    cache_id: egui::Id,
    character: &data::Character,
    contract: &FeatureContract,
    values: &BTreeMap<String, f64>,
) -> CachedWhatIfEval {
    let prev_model_id = character.previous.as_ref().and_then(|m| m.digest().ok());
    if let Some(cached) = ui.data(|d| d.get_temp::<CachedWhatIfEval>(cache_id)) {
        if cached.numerical == character.numerical
            && cached.model_id == character.baseline.model
            && cached.prev_model_id == prev_model_id
            && what_if_values_eq(&cached.values, values)
        {
            return cached;
        }
    }
    let appraisal = build_what_if_appraisal(values);
    let current = character
        .model
        .evaluate(contract, &appraisal)
        .map(Arc::new)
        .map_err(|e| e.to_string());
    let (comparison, cmp_short, cmp_full) = match &character.previous {
        Some(prev_model) => match prev_model.evaluate(contract, &appraisal) {
            Ok(v) => (
                Arc::new(v),
                "○ Prior",
                "Prior active epoch evaluated on the same live inputs",
            ),
            Err(_) => (
                Arc::new(character.baseline.clone()),
                "○ Base",
                "All-unknown baseline",
            ),
        },
        None => (
            Arc::new(character.baseline.clone()),
            "○ Base",
            "All-unknown baseline",
        ),
    };
    let entry = CachedWhatIfEval {
        numerical: character.numerical.clone(),
        model_id: character.baseline.model.clone(),
        prev_model_id,
        values: values.clone(),
        current,
        comparison,
        cmp_short,
        cmp_full,
    };
    ui.data_mut(|d| d.insert_temp(cache_id, entry.clone()));
    entry
}

fn build_what_if_appraisal(values: &BTreeMap<String, f64>) -> Appraisal {
    Appraisal {
        features: values
            .iter()
            .filter(|(_, v)| v.is_finite())
            .map(|(axis, v)| {
                (
                    axis.clone(),
                    ai_personas::persona_model::FeatureValue {
                        value: Some((*v).clamp(-1.0_f64, 1.0_f64)),
                        evidence: Vec::new(),
                        interpretation: "Live What-If Synth input".into(),
                    },
                )
            })
            .collect(),
        reconsideration: None,
    }
}

fn compute_input_wiring(
    model: &ai_personas::persona_model::ModelPackage,
    contract: &FeatureContract,
) -> BTreeMap<String, Vec<String>> {
    let n_in = contract.inputs.len();
    let n_out = contract.outputs.len();
    let mut hidden_outputs: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    for param in &model.parameters {
        if param.tensor == Tensor::Output
            && param.value != 0.0_f64
            && param.value.is_finite()
            && param.row < n_out
        {
            hidden_outputs
                .entry(param.column)
                .or_default()
                .insert(param.row);
        }
    }
    let mut raw: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
    for param in &model.parameters {
        if param.value == 0.0_f64 || !param.value.is_finite() {
            continue;
        }
        let in_idx = param.column / 2;
        if in_idx >= n_in {
            continue;
        }
        match param.tensor {
            Tensor::Direct if param.row < n_out => {
                raw.entry(in_idx).or_default().insert(param.row);
            }
            Tensor::Hidden => {
                if let Some(outs) = hidden_outputs.get(&param.row) {
                    raw.entry(in_idx).or_default().extend(outs.iter().copied());
                }
            }
            _ => {}
        }
    }
    let mut out = BTreeMap::new();
    for (in_idx, out_rows) in raw {
        let names: Vec<String> = out_rows
            .into_iter()
            .filter_map(|r| contract.outputs.get(r).map(|a| title(&a.id)))
            .collect();
        if !names.is_empty() {
            out.insert(contract.inputs[in_idx].id.clone(), names);
        }
    }
    out
}

/// Recessed `-1.0..+1.0` bipolar fader with live model wiring badge (`→ N` teal vs `unwired` muted)
/// and full axis-meaning tooltip.
#[allow(clippy::too_many_arguments)]
fn what_if_bipolar_fader(
    ui: &mut Ui,
    id: impl std::hash::Hash,
    value: &mut Option<f32>,
    label: &str,
    meaning: &str,
    wired_outputs: &[String],
    tone: Color32,
) -> bool {
    let p = theme::palette(ui);
    let ink = p.ink(tone);
    let mut changed = false;
    let is_wired = !wired_outputs.is_empty();
    let current = value.map(|v| {
        if v.is_finite() {
            v.clamp(-1.0_f32, 1.0_f32)
        } else {
            0.0_f32
        }
    });

    let wiring_tip = if is_wired {
        format!(
            "Wired to {} → {}",
            counted(wired_outputs.len() as u64, "output axis", "output axes"),
            wired_outputs.join(", ")
        )
    } else {
        "Unwired in active model (no active outgoing weights)".to_owned()
    };

    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0_f32;
        ui.horizontal(|ui| {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 5.0_f32;
                let (readout_rich, readout_fill, readout_border, readout_tip) = match current {
                    Some(v) if v.abs() < 1e-4_f32 => {
                        let fill = p.wash(TEAL);
                        (
                            design::mono_bold("0.00 · k=1", 10.2_f32).color(p.ink_on(TEAL, fill)),
                            fill,
                            p.border_for(TEAL),
                            "Checked Neutral (0.00 · k=1) — click to clear back to Untested (k=0)",
                        )
                    }
                    Some(v) => {
                        let fill = p.field;
                        (
                            design::mono_bold(format!("{v:+.2}"), 11.0_f32).color(ink),
                            fill,
                            p.border,
                            "Known weather value (k=1) — click to snap to Checked Neutral (0.00 · k=1)",
                        )
                    }
                    None => (
                        RichText::new("k=0")
                            .monospace()
                            .size(10.2_f32)
                            .color(p.muted),
                        p.field,
                        p.border,
                        "Untested Ignorance (k=0) — click to toggle Checked Neutral (0.00 · k=1)",
                    ),
                };
                let toggle_btn = egui::Button::new(readout_rich)
                    .fill(readout_fill)
                    .stroke(Stroke::new(0.8_f32, readout_border))
                    .corner_radius(4)
                    .small();
                if ui
                    .add(toggle_btn)
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(readout_tip)
                    .clicked()
                {
                    match current {
                        Some(v) if v.abs() < 1e-4_f32 => {
                            *value = None;
                        }
                        _ => {
                            *value = Some(0.0_f32);
                        }
                    }
                    changed = true;
                }

                // Live model wiring micro-tag (`→ N` teal when wired vs muted `unwired`)
                let (badge_text, badge_hue, strong) = if is_wired {
                    (format!("→ {}", wired_outputs.len()), TEAL, true)
                } else {
                    ("unwired".to_owned(), p.muted, false)
                };
                let badge_tint = p.ink(badge_hue);
                let badge_fill = if strong {
                    badge_tint.gamma_multiply(if p.dark { 0.16_f32 } else { 0.11_f32 })
                } else {
                    p.field
                };
                let badge_ink = if strong {
                    p.ink_on(badge_hue, badge_fill)
                } else {
                    p.muted.gamma_multiply(0.85_f32)
                };
                let badge_stroke = if strong {
                    Stroke::new(0.75_f32, badge_tint.gamma_multiply(0.42_f32))
                } else {
                    Stroke::new(0.65_f32, p.hairline)
                };
                egui::Frame::new()
                    .fill(badge_fill)
                    .stroke(badge_stroke)
                    .corner_radius(4)
                    .inner_margin(egui::Margin::symmetric(4, 0))
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(badge_text)
                                    .monospace()
                                    .size(9.5_f32)
                                    .color(badge_ink),
                            )
                            .wrap_mode(egui::TextWrapMode::Extend)
                            .selectable(false),
                        )
                    })
                    .response
                    .on_hover_text(&wiring_tip);

                ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                    let label_rich = if current.is_some() {
                        design::semibold(label, 12.5_f32).color(p.text)
                    } else if is_wired {
                        RichText::new(label).size(12.5_f32).color(p.text)
                    } else {
                        RichText::new(label).size(12.5_f32).color(p.muted)
                    };
                    ui.add(egui::Label::new(label_rich).truncate())
                        .on_hover_text(format!("{label}\n{meaning}\n{wiring_tip}"));
                });
            });
        });

        let track_w = ui.available_width().max(80.0_f32);
        let track_h = 18.0_f32;
        let (track_rect, _) =
            ui.allocate_exact_size(egui::vec2(track_w, track_h), egui::Sense::hover());
        let interact_id = ui.id().with(("what-if-bipolar-fader", id));
        let mut resp = ui.interact(track_rect, interact_id, egui::Sense::click_and_drag());
        resp = resp.on_hover_cursor(egui::CursorIcon::ResizeHorizontal);

        let pad_x = 7.0_f32;
        let x_min = track_rect.left() + pad_x;
        let x_max = (track_rect.right() - pad_x).max(x_min + 1.0_f32);
        let x_mid = (x_min + x_max) * 0.5_f32;
        let cy = track_rect.center().y;
        let slot_h = 8.0_f32;
        let slot = egui::Rect::from_min_max(
            egui::pos2(x_min, cy - slot_h * 0.5_f32),
            egui::pos2(x_max, cy + slot_h * 0.5_f32),
        );

        let shift_held = ui.input(|i| i.modifiers.shift);
        if resp.double_clicked() || resp.secondary_clicked() {
            if value.is_some() {
                *value = None;
                changed = true;
            }
        } else if resp.dragged() || resp.clicked() {
            if let Some(pos) = resp.interact_pointer_pos() {
                let t = ((pos.x - x_min) / (x_max - x_min)).clamp(0.0_f32, 1.0_f32);
                let raw = t * 2.0_f32 - 1.0_f32;
                let snapped = if !shift_held && raw.abs() < 0.03_f32 {
                    0.0_f32
                } else {
                    (raw * 100.0_f32).round() / 100.0_f32
                };
                if current.is_none_or(|prev| (prev - snapped).abs() > 1e-4_f32) {
                    *value = Some(snapped);
                    changed = true;
                }
            }
        }
        if resp.has_focus() {
            let step = if shift_held { 0.01_f32 } else { 0.05_f32 };
            let (left_k, right_k, clear_k) = ui.input(|i| {
                (
                    i.key_pressed(egui::Key::ArrowLeft),
                    i.key_pressed(egui::Key::ArrowRight),
                    i.key_pressed(egui::Key::Delete) || i.key_pressed(egui::Key::Backspace),
                )
            });
            if clear_k && value.is_some() {
                *value = None;
                changed = true;
            } else if left_k || right_k {
                let base = current.unwrap_or(0.0_f32);
                let delta = if right_k { step } else { -step };
                let next =
                    (((base + delta).clamp(-1.0_f32, 1.0_f32)) * 100.0_f32).round() / 100.0_f32;
                if current.is_none_or(|prev| (prev - next).abs() > 1e-4_f32) {
                    *value = Some(next);
                    changed = true;
                }
            }
        }

        let live_val = value.map(|v| {
            if v.is_finite() {
                v.clamp(-1.0_f32, 1.0_f32)
            } else {
                0.0_f32
            }
        });
        let hovered = resp.hovered() || resp.dragged() || resp.has_focus();
        let painter = ui.painter();

        if let Some(v) = live_val {
            let slot_fill = if p.dark { p.plinth } else { p.field };
            let slot_stroke = if resp.has_focus() {
                Stroke::new(1.2_f32, ink)
            } else if hovered {
                Stroke::new(1.0_f32, p.border.lerp_to_gamma(ink, 0.45_f32))
            } else {
                Stroke::new(
                    1.0_f32,
                    if p.dark {
                        p.border
                    } else {
                        p.border.lerp_to_gamma(p.muted, 0.58_f32)
                    },
                )
            };
            painter.rect(slot, 4.0_f32, slot_fill, slot_stroke, egui::StrokeKind::Inside);

            let notch_col = p.muted.gamma_multiply(if p.dark { 0.65_f32 } else { 0.72_f32 });
            painter.line_segment(
                [
                    egui::pos2(x_mid, slot.top() - 3.0_f32),
                    egui::pos2(x_mid, slot.bottom() + 3.0_f32),
                ],
                Stroke::new(1.0_f32, notch_col),
            );
            for end_x in [x_min + 1.0_f32, x_max - 1.0_f32] {
                painter.line_segment(
                    [egui::pos2(end_x, slot.top() - 1.5_f32), egui::pos2(end_x, slot.top())],
                    Stroke::new(0.8_f32, p.hairline),
                );
            }

            let x_val = x_min + (v + 1.0_f32) * 0.5_f32 * (x_max - x_min);
            if (x_val - x_mid).abs() >= 1.0_f32 {
                let fill_rect = egui::Rect::from_min_max(
                    egui::pos2(x_mid.min(x_val), slot.top() + 1.0_f32),
                    egui::pos2(x_mid.max(x_val), slot.bottom() - 1.0_f32),
                );
                painter.rect_filled(
                    fill_rect,
                    2.5_f32,
                    ink.gamma_multiply(if p.dark { 0.48_f32 } else { 0.65_f32 }),
                );
            }

            let thumb_r = if resp.dragged() { 7.0_f32 } else { 6.2_f32 };
            let thumb_c = egui::pos2(x_val, cy);
            painter.circle_filled(
                thumb_c,
                thumb_r + 1.0_f32,
                if p.dark {
                    Color32::from_rgba_unmultiplied(0, 0, 0, 95)
                } else {
                    Color32::from_rgba_unmultiplied(28, 25, 22, 24)
                },
            );
            let thumb_fill = if resp.dragged() { ink } else { p.panel };
            painter.circle_filled(thumb_c, thumb_r, thumb_fill);
            painter.circle_stroke(thumb_c, thumb_r, Stroke::new(1.5_f32, ink));
            let pip_col = if resp.dragged() {
                if p.dark {
                    Color32::from_rgb(35, 29, 26)
                } else {
                    Color32::from_rgb(255, 253, 248)
                }
            } else {
                ink
            };
            painter.circle_filled(thumb_c, 2.0_f32, pip_col);
        } else {
            // Untested Ignorance (0.00, k=0): high-contrast dashed centerline + hollow dashed origin ring
            let trough_col = if resp.has_focus() {
                ink.gamma_multiply(0.88_f32)
            } else if hovered {
                p.muted.gamma_multiply(0.92_f32)
            } else if p.dark {
                Color32::from_rgb(104, 112, 132)
            } else {
                p.border.lerp_to_gamma(p.muted, 0.58_f32)
            };
            let trough_w = if p.dark { 1.5_f32 } else { 1.25_f32 };
            let tick_col = if hovered {
                p.muted.gamma_multiply(0.90_f32)
            } else if p.dark {
                Color32::from_rgb(116, 124, 144)
            } else {
                p.muted.gamma_multiply(0.68_f32)
            };
            painter.extend(egui::Shape::dashed_line(
                &[egui::pos2(x_min, cy), egui::pos2(x_max, cy)],
                Stroke::new(trough_w, trough_col),
                4.0_f32,
                3.0_f32,
            ));
            painter.line_segment(
                [
                    egui::pos2(x_mid, slot.top() - 2.5_f32),
                    egui::pos2(x_mid, slot.bottom() + 2.5_f32),
                ],
                Stroke::new(1.0_f32, tick_col),
            );
            painter.circle_filled(egui::pos2(x_mid, cy), 4.6_f32, p.panel);
            widgets::paint_dashed_circle(
                painter,
                egui::pos2(x_mid, cy),
                4.6_f32,
                Stroke::new(1.2_f32, if hovered { ink } else { tick_col }),
                8,
            );
        }

        if resp.hovered() {
            let tip = match live_val {
                Some(v) if v.abs() < 1e-4_f32 => format!(
                    "{label}: 0.00 (Checked Neutral · k=1)\nExplicitly evaluated at zero — distinct from Untested (k=0)\n{meaning}\n{wiring_tip}\nDrag to adjust · double-click or click badge to clear to k=0"
                ),
                Some(v) => format!(
                    "{label}: {v:+.2} (known · k=1)\n{meaning}\n{wiring_tip}\nDrag to adjust · double-click to clear to k=0"
                ),
                None => format!(
                    "{label}: Untested (0.00 · k=0)\nOmitted from Passing Weather — distinct from Checked Neutral (0.00, k=1)\n{meaning}\n{wiring_tip}\nClick or drag to set · click k=0 badge for Checked Neutral"
                ),
            };
            resp.on_hover_text(tip);
        }
    });

    changed
}

impl App {
    /// Lens 4: `What-If Synth` — Interactive 18-channel compact slider console live-driving
    /// the Persistent Left 12-Axis Compass & E1-vs-E2 delta readout, with zero bottom clipping.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn character_what_if_lens(
        &mut self,
        ui: &mut Ui,
        character: &data::Character,
        contract: &FeatureContract,
        epoch: u64,
        synth_id: egui::Id,
        avail_h: f32,
        split: bool,
    ) {
        let p = theme::palette(ui);
        let hue = self.color(&self.persona);
        let mut synth = ui
            .data(|d| d.get_temp::<WhatIfSynthState>(synth_id))
            .unwrap_or_default();
        let mut dirty = false;

        // Single-row compact Preset & Mode Ribbon (keeps "High ambiguity" selector intact!)
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(5.0_f32, 4.0_f32);
            if ui
                .selectable_label(!synth.single_axis_mode, "18-Channel")
                .on_hover_text("Interactive 18-channel situational & VAD synth board")
                .clicked()
            {
                synth.single_axis_mode = false;
                dirty = true;
            }
            if ui
                .selectable_label(synth.single_axis_mode, "Single-Axis")
                .on_hover_text("Focused single-axis explorer with full feature meaning")
                .clicked()
            {
                synth.single_axis_mode = true;
                dirty = true;
            }
            design::pill_tag(
                ui,
                "Passing Weather Sandbox · Climate Weights Locked",
                PURPLE,
                false,
                true,
            )
            .on_hover_text(
                "Local preview — varies Passing Weather [value, known] channels without modifying Enduring Climate weights or writing workspace records",
            );
            if !synth.single_axis_mode {
                ui.separator();
                if ui
                    .small_button("High ambiguity")
                    .on_hover_text("High ambiguity + uncertainty + consequence + low reversibility")
                    .clicked()
                {
                    synth.values.clear();
                    synth.values.insert("ambiguity".into(), 0.85_f64);
                    synth.values.insert("uncertainty".into(), 0.80_f64);
                    synth.values.insert("consequence".into(), 0.90_f64);
                    synth.values.insert("reversibility".into(), -0.75_f64);
                    dirty = true;
                }
                if ui
                    .small_button("Conflict")
                    .on_hover_text("Evidence conflict + criticism + uncertainty + elevated arousal")
                    .clicked()
                {
                    synth.values.clear();
                    synth.values.insert("evidence_conflict".into(), 0.85_f64);
                    synth.values.insert("criticism".into(), 0.75_f64);
                    synth.values.insert("uncertainty".into(), 0.60_f64);
                    synth.values.insert("arousal".into(), 0.55_f64);
                    dirty = true;
                }
                if ui
                    .small_button("Peer collab")
                    .on_hover_text("Peer relevance + social opportunity + integration gap + positive valence")
                    .clicked()
                {
                    synth.values.clear();
                    synth.values.insert("peer_relevance".into(), 0.85_f64);
                    synth.values.insert("social_opportunity".into(), 0.75_f64);
                    synth.values.insert("integration_gap".into(), 0.65_f64);
                    synth.values.insert("valence".into(), 0.50_f64);
                    dirty = true;
                }
                if let Some((rec_eval, true)) = self.evaluation(InputView::Recorded) {
                    if ui
                        .small_button("Load recorded")
                        .on_hover_text("Copy the persona's latest recorded appraisal values into the synth")
                        .clicked()
                    {
                        synth.values.clear();
                        for (k, feat) in &rec_eval.appraisal.features {
                            if let Some(v) = feat.value.filter(|v| v.is_finite()) {
                                synth.values.insert(k.clone(), v);
                            }
                        }
                        dirty = true;
                    }
                }
                if ui
                    .add_enabled(!synth.values.is_empty(), egui::Button::new("Reset").small())
                    .clicked()
                {
                    synth.values.clear();
                    dirty = true;
                }
            }
        });
        ui.add_space(4.0_f32);

        if synth.single_axis_mode {
            self.explorer.sync_from(&character.model.persona, &synth.values);
            scroll_or_inline(
                ui,
                "character-explorer",
                split,
                Some((avail_h - 34.0_f32).max(200.0_f32)),
                |ui| {
                    self.explorer.show(ui, character);
                },
            );
            if synth.values != *self.explorer.values() {
                synth.values = self.explorer.values().clone();
                dirty = true;
            }
            if dirty {
                ui.data_mut(|d| d.insert_temp(synth_id, synth));
                ui.ctx().request_repaint();
            }
            return;
        }

        let input_wiring = compute_input_wiring(&character.model, contract);
        let mut va_coupled_set: BTreeSet<&str> = BTreeSet::new();
        for va_key in ["valence", "arousal"] {
            if let Some(outs) = input_wiring.get(va_key) {
                for name in outs {
                    va_coupled_set.insert(name.as_str());
                }
            }
        }
        let va_coupled_outputs: Vec<String> = contract
            .outputs
            .iter()
            .map(|a| title(&a.id))
            .filter(|name| va_coupled_set.contains(name.as_str()))
            .collect();

        let scroll_id = egui::Id::new(("mind-what-if-synth", &self.persona));
        let what_if_cache_id =
            egui::Id::new(("what-if-eval-cache", &self.root, &self.persona));
        let active_adoption = super::find_adoption(self.records("adoptions"), &self.persona, epoch);
        let rollback_restored_epoch = active_adoption.and_then(|a| {
            let b = super::adoption_body(a);
            (b["transition"].as_str() == Some("rollback"))
                .then(|| b["restored_from_epoch"].as_u64().filter(|&ep| ep > 0))
                .flatten()
        });
        let active_is_rollback = rollback_restored_epoch.is_some()
            || active_adoption.is_some_and(|a| {
                super::adoption_body(a)["transition"].as_str() == Some("rollback")
            });
        let render_body = |ui: &mut Ui| {
            // Interactive 2D Valence × Arousal Circumplex Pad wired live to valence & arousal channels
            if render_affective_circumplex_pad(
                ui,
                &mut synth.values,
                hue,
                &va_coupled_outputs,
                epoch,
            ) {
                dirty = true;
            }
            ui.add_space(5.0_f32);

            // Live 12-Axis Forward Response (memoized when synth values & model are unchanged!)
            let cached_eval = resolve_what_if_eval(
                ui,
                what_if_cache_id,
                character,
                contract,
                &synth.values,
            );
            let comparison_eval = &cached_eval.comparison;
            let cmp_short = cached_eval.cmp_short;
            let cmp_full = if cmp_short == "○ Prior" && epoch > 1 {
                match rollback_restored_epoch {
                    Some(anc) => format!(
                        "Epoch {} → Epoch {epoch} (restored E{anc}) · Prior active epoch evaluated on the same live inputs",
                        epoch - 1
                    ),
                    None if active_is_rollback => format!(
                        "Epoch {} → Epoch {epoch} (rollback) · Prior active epoch evaluated on the same live inputs",
                        epoch - 1
                    ),
                    None => format!(
                        "Epoch {} → Epoch {epoch} · Prior active epoch evaluated on the same live inputs",
                        epoch - 1
                    ),
                }
            } else {
                cached_eval.cmp_full.to_owned()
            };

            struct WhatIfShift<'a> {
                axis: &'a ai_personas::persona_model::Axis,
                old: f64,
                val: f64,
                delta: f64,
                reversed: bool,
            }

            // Compact Forward Inclination Response strip ABOVE the 18-channel racks so live shifts
            // and top active-vs-base/prior deltas stay 100% visible above the fold.
            match &cached_eval.current {
                Ok(current) => {
                    let mut all_shifts: Vec<WhatIfShift<'_>> = contract
                        .outputs
                        .iter()
                        .filter_map(|ax| {
                            let val = current.outputs.get(&ax.id)?.value;
                            let old = comparison_eval.outputs.get(&ax.id)?.value;
                            if !val.is_finite() || !old.is_finite() {
                                return None;
                            }
                            let delta = val - old;
                            let reversed = val * old < 0.0_f64 && delta.abs() > 1e-4_f64;
                            (delta.abs() >= 0.01_f64 || reversed).then_some(WhatIfShift {
                                axis: ax,
                                old,
                                val,
                                delta,
                                reversed,
                            })
                        })
                        .collect();
                    let reversals = all_shifts.iter().filter(|sh| sh.reversed).count();
                    all_shifts.sort_by(|a, b| {
                        b.reversed
                            .cmp(&a.reversed)
                            .then_with(|| b.delta.abs().total_cmp(&a.delta.abs()))
                            .then_with(|| a.axis.id.cmp(&b.axis.id))
                    });
                    all_shifts.truncate(3);

                    let summary_rows: Vec<WhatIfShift<'_>> = if !all_shifts.is_empty() {
                        all_shifts
                            .iter()
                            .map(|sh| WhatIfShift {
                                axis: sh.axis,
                                old: sh.old,
                                val: sh.val,
                                delta: sh.delta,
                                reversed: sh.reversed,
                            })
                            .collect()
                    } else {
                        let mut rest_top: Vec<WhatIfShift<'_>> = contract
                            .outputs
                            .iter()
                            .filter_map(|ax| {
                                let val = current.outputs.get(&ax.id)?.value;
                                let old = comparison_eval.outputs.get(&ax.id)?.value;
                                if !val.is_finite() || !old.is_finite() {
                                    return None;
                                }
                                Some(WhatIfShift {
                                    axis: ax,
                                    old,
                                    val,
                                    delta: val - old,
                                    reversed: false,
                                })
                            })
                            .collect();
                        rest_top.sort_by(|a, b| {
                            b.val
                                .abs()
                                .total_cmp(&a.val.abs())
                                .then_with(|| a.axis.id.cmp(&b.axis.id))
                        });
                        rest_top.truncate(3);
                        rest_top
                    };

                    card(ui)
                        .inner_margin(egui::Margin::symmetric(10, 5))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.spacing_mut().item_spacing.y = 3.0_f32;
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
                                eyebrow(ui, "Forward inclination response");
                                ui.label(
                                    RichText::new("● Active")
                                        .size(10.5_f32)
                                        .color(p.ink(hue)),
                                )
                                .on_hover_text("Active model evaluated on the live fader channels");
                                ui.label(
                                    RichText::new(cmp_short)
                                        .size(10.5_f32)
                                        .color(p.ink(PURPLE)),
                                )
                                .on_hover_text(cmp_full.as_str());
                                if reversals > 0 {
                                    let rev_tip = format!(
                                        "{} across zero between active and comparison",
                                        counted(
                                            reversals as u64,
                                            "polarity reversal",
                                            "polarity reversals"
                                        )
                                    );
                                    tip_badge(
                                        ui,
                                        &format!("↔ {reversals} rev"),
                                        theme::ACCENT,
                                        Some(&rev_tip),
                                    );
                                }
                                if all_shifts.is_empty() {
                                    ui.label(
                                        RichText::new("Move faders to preview top-3 shifts")
                                            .size(10.2_f32)
                                            .color(p.muted),
                                    );
                                } else {
                                    ui.label(
                                        RichText::new("TOP SHIFTS")
                                            .monospace()
                                            .size(10.0_f32)
                                            .color(p.muted),
                                    );
                                    for (idx, sh) in all_shifts.iter().enumerate() {
                                        let rank = idx + 1;
                                        let col = if sh.reversed {
                                            theme::ACCENT
                                        } else if sh.delta >= 0.0_f64 {
                                            TEAL
                                        } else {
                                            p.amber
                                        };
                                        let pill = if sh.reversed {
                                            format!(
                                                "#{rank} ↔ {} {:+.2}",
                                                widgets::short_axis_label(&sh.axis.id),
                                                sh.delta
                                            )
                                        } else {
                                            format!(
                                                "#{rank} {} {:+.2}",
                                                widgets::short_axis_label(&sh.axis.id),
                                                sh.delta
                                            )
                                        };
                                        let tip = format!(
                                            "Top behavioral shift #{rank} · {}\n{}\nComparison: {:+.4} → Active: {:+.4} (Δ {:+.4}){}",
                                            title(&sh.axis.id),
                                            sh.axis.meaning,
                                            sh.old,
                                            sh.val,
                                            sh.delta,
                                            if sh.reversed {
                                                "\n↔ Polarity reversal across zero"
                                            } else {
                                                ""
                                            }
                                        );
                                        tip_badge(ui, &pill, col, Some(&tip));
                                    }
                                }
                            });

                            if !summary_rows.is_empty() {
                                let paint_mini = |ui: &mut Ui, sh: &WhatIfShift<'_>| {
                                    let active_col = p.ink(if sh.val >= 0.0_f64 {
                                        hue
                                    } else {
                                        theme::ACCENT
                                    });
                                    let cmp_col = p.ink(PURPLE);
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 4.0_f32;
                                        ui.add(
                                            egui::Label::new(
                                                design::semibold(
                                                    widgets::short_axis_label(&sh.axis.id),
                                                    10.8_f32,
                                                )
                                                .color(if sh.reversed {
                                                    p.ink(theme::ACCENT)
                                                } else {
                                                    p.text
                                                }),
                                            )
                                            .truncate(),
                                        )
                                        .on_hover_text(format!(
                                            "{}\n{}\nActive: {:+.4} · Comparison: {:+.4} (Δ {:+.4})",
                                            title(&sh.axis.id),
                                            sh.axis.meaning,
                                            sh.val,
                                            sh.old,
                                            sh.delta
                                        ));
                                        let reserve = if sh.delta.abs() >= 0.01_f64 {
                                            78.0_f32
                                        } else {
                                            42.0_f32
                                        };
                                        let bar_w = (ui.available_width() - reserve).max(34.0_f32);
                                        let (rect, resp) = ui.allocate_exact_size(
                                            egui::vec2(bar_w, 14.0_f32),
                                            egui::Sense::hover(),
                                        );
                                        let y = rect.center().y;
                                        let x = |v: f64| {
                                            egui::lerp(
                                                (rect.left() + 3.0_f32)..=(rect.right() - 3.0_f32),
                                                0.5_f32
                                                    + (v.clamp(-1.0_f64, 1.0_f64) as f32) * 0.5_f32,
                                            )
                                        };
                                        let painter = ui.painter();
                                        painter.line_segment(
                                            [egui::pos2(x(-1.0_f64), y), egui::pos2(x(1.0_f64), y)],
                                            Stroke::new(
                                                1.0_f32,
                                                if p.dark {
                                                    p.border
                                                } else {
                                                    p.border.lerp_to_gamma(p.muted, 0.58_f32)
                                                },
                                            ),
                                        );
                                        painter.line_segment(
                                            [
                                                egui::pos2(x(0.0_f64), y - 3.0_f32),
                                                egui::pos2(x(0.0_f64), y + 3.0_f32),
                                            ],
                                            Stroke::new(0.9_f32, p.muted),
                                        );
                                        painter.line_segment(
                                            [egui::pos2(x(sh.old), y), egui::pos2(x(sh.val), y)],
                                            Stroke::new(
                                                1.8_f32,
                                                if sh.reversed {
                                                    p.ink(theme::ACCENT)
                                                } else {
                                                    active_col
                                                },
                                            ),
                                        );
                                        painter.circle_stroke(
                                            egui::pos2(x(sh.old), y),
                                            3.6_f32,
                                            Stroke::new(1.25_f32, cmp_col),
                                        );
                                        painter.circle_filled(
                                            egui::pos2(x(sh.val), y),
                                            2.6_f32,
                                            active_col,
                                        );
                                        resp.on_hover_text(format!(
                                            "{}\nActive: {:+.4}\nComparison: {:+.4} (Δ {:+.4}){}",
                                            title(&sh.axis.id),
                                            sh.val,
                                            sh.old,
                                            sh.delta,
                                            if sh.reversed {
                                                "\n↔ Polarity reversal"
                                            } else {
                                                ""
                                            }
                                        ));
                                        ui.label(
                                            design::mono_bold(format!("{:+.2}", sh.val), 10.5_f32)
                                                .color(active_col),
                                        );
                                        if sh.delta.abs() >= 0.01_f64 {
                                            let tag = if sh.reversed {
                                                format!("↔{:+.2}", sh.delta)
                                            } else {
                                                format!("{:+.2}", sh.delta)
                                            };
                                            ui.label(
                                                RichText::new(tag)
                                                    .monospace()
                                                    .size(9.5_f32)
                                                    .color(if sh.reversed {
                                                        p.ink(theme::ACCENT)
                                                    } else {
                                                        p.muted
                                                    }),
                                            );
                                        }
                                    });
                                };
                                if ui.available_width() >= 580.0_f32 {
                                    ui.columns(summary_rows.len(), |cols| {
                                        for (idx, sh) in summary_rows.iter().enumerate() {
                                            paint_mini(&mut cols[idx], sh);
                                        }
                                    });
                                } else {
                                    for sh in &summary_rows {
                                        paint_mini(ui, sh);
                                    }
                                }
                            }
                        });
                    ui.add_space(5.0_f32);
                }
                Err(e) => {
                    ui.colored_label(p.ink(theme::ACCENT), e);
                    ui.add_space(5.0_f32);
                }
            }

            // Partition 18 inputs cleanly from contract: 6 Epistemic/Risk, 9 Work/Social, 3 VAD
            let mut epistemic = Vec::new();
            let mut work_social = Vec::new();
            let mut vad_axes = Vec::new();
            for axis in &contract.inputs {
                if matches!(axis.id.as_str(), "valence" | "arousal" | "dominance") {
                    vad_axes.push(axis);
                } else if matches!(
                    axis.id.as_str(),
                    "uncertainty"
                        | "ambiguity"
                        | "novelty"
                        | "evidence_conflict"
                        | "consequence"
                        | "reversibility"
                ) {
                    epistemic.push(axis);
                } else {
                    work_social.push(axis);
                }
            }

            let render_rack = |ui: &mut Ui,
                               rack_title: &str,
                               rack_accent: Color32,
                               axes: &[&ai_personas::persona_model::Axis],
                               values: &mut BTreeMap<String, f64>,
                               changed_flag: &mut bool| {
                card(ui)
                    .inner_margin(egui::Margin::symmetric(8, 5))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 2.0_f32;
                        let active_cnt = axes
                            .iter()
                            .filter(|a| values.contains_key(&a.id))
                            .count();
                        ui.horizontal(|ui| {
                            ui.label(
                                design::mono_bold(rack_title.to_uppercase(), 10.0_f32)
                                    .color(p.ink(rack_accent)),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new(format!("{active_cnt}/{}", axes.len()))
                                            .monospace()
                                            .size(10.0_f32)
                                            .color(p.muted),
                                    );
                                },
                            );
                        });
                        ui.add_space(3.0_f32);
                        for axis in axes {
                            let mut opt_val: Option<f32> = values
                                .get(&axis.id)
                                .copied()
                                .filter(|v| v.is_finite())
                                .map(|v| v as f32);
                            let fader_tone = match opt_val {
                                Some(v)
                                    if matches!(
                                        axis.id.as_str(),
                                        "valence" | "arousal" | "dominance"
                                    ) =>
                                {
                                    vad_semantic_hue(&axis.id, f64::from(v))
                                }
                                Some(v) if v < 0.0_f32 => theme::ACCENT,
                                _ => rack_accent,
                            };
                            let axis_title = title(&axis.id);
                            let wired_outs = input_wiring
                                .get(&axis.id)
                                .map(Vec::as_slice)
                                .unwrap_or(&[]);
                            if what_if_bipolar_fader(
                                ui,
                                ("what-if-fader", &axis.id),
                                &mut opt_val,
                                &axis_title,
                                &axis.meaning,
                                wired_outs,
                                fader_tone,
                            ) {
                                match opt_val {
                                    Some(v) => {
                                        values.insert(axis.id.clone(), f64::from(v));
                                    }
                                    None => {
                                        values.remove(&axis.id);
                                    }
                                }
                                *changed_flag = true;
                            }
                            ui.add_space(1.5_f32);
                        }
                    });
            };

            // Two-column balanced rack layout when wide enough (>= 720px) for full fader tracks:
            // Left column: Epistemic & Risk (6) + Affective VAD (3) = 9 rows
            // Right column: Work & Social (9) = 9 rows!
            if ui.available_width() >= 720.0_f32 {
                ui.columns(2, |cols| {
                    render_rack(
                        &mut cols[0],
                        "Epistemic & Risk",
                        TEAL,
                        &epistemic,
                        &mut synth.values,
                        &mut dirty,
                    );
                    cols[0].add_space(6.0_f32);
                    render_rack(
                        &mut cols[0],
                        "Affective (VAD)",
                        VAD_WARM_ROSE,
                        &vad_axes,
                        &mut synth.values,
                        &mut dirty,
                    );
                    render_rack(
                        &mut cols[1],
                        "Work & Social",
                        PURPLE,
                        &work_social,
                        &mut synth.values,
                        &mut dirty,
                    );
                });
            } else {
                render_rack(
                    ui,
                    "Epistemic & Risk",
                    TEAL,
                    &epistemic,
                    &mut synth.values,
                    &mut dirty,
                );
                ui.add_space(6.0_f32);
                render_rack(
                    ui,
                    "Work & Social",
                    PURPLE,
                    &work_social,
                    &mut synth.values,
                    &mut dirty,
                );
                ui.add_space(6.0_f32);
                render_rack(
                    ui,
                    "Affective (VAD)",
                    VAD_WARM_ROSE,
                    &vad_axes,
                    &mut synth.values,
                    &mut dirty,
                );
            }

            if let Ok(current) = &cached_eval.current {
                ui.add_space(6.0_f32);
                card(ui)
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 2.0_f32;
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                            eyebrow(ui, "All 12 inclinations · active vs comparison");
                            ui.label(
                                RichText::new("● Active")
                                    .size(10.8_f32)
                                    .color(p.ink(hue)),
                            )
                            .on_hover_text("Active model evaluated on the live fader channels");
                            ui.label(
                                RichText::new(cmp_short)
                                    .size(10.8_f32)
                                    .color(p.ink(PURPLE)),
                            )
                            .on_hover_text(cmp_full.as_str());
                        });
                        ui.add_space(4.0_f32);

                        let paint_row =
                            |ui: &mut Ui, axis: &ai_personas::persona_model::Axis| {
                                let val = current
                                    .outputs
                                    .get(&axis.id)
                                    .map(|o| o.value)
                                    .unwrap_or(0.0_f64);
                                let old = comparison_eval
                                    .outputs
                                    .get(&axis.id)
                                    .map(|o| o.value)
                                    .unwrap_or(0.0_f64);
                                let delta = val - old;
                                let reversed = val * old < 0.0_f64 && delta.abs() > 1e-4_f64;
                                let active_col =
                                    p.ink(if val >= 0.0_f64 { hue } else { theme::ACCENT });
                                let cmp_col = p.ink(PURPLE);

                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                                    ui.add_sized(
                                        [88.0_f32, 18.0_f32],
                                        egui::Label::new(
                                            design::semibold(title(&axis.id), 11.5_f32).color(
                                                if reversed {
                                                    p.ink(theme::ACCENT)
                                                } else {
                                                    p.text
                                                },
                                            ),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(&axis.meaning);
                                    let bar_w = (ui.available_width() - 96.0_f32).max(60.0_f32);
                                    let (rect, resp) = ui.allocate_exact_size(
                                        egui::vec2(bar_w, 16.0_f32),
                                        egui::Sense::hover(),
                                    );
                                    let y = rect.center().y;
                                    let x = |v: f64| {
                                        egui::lerp(
                                            (rect.left() + 4.0_f32)..=(rect.right() - 4.0_f32),
                                            0.5_f32 + (v.clamp(-1.0_f64, 1.0_f64) as f32) * 0.5_f32,
                                        )
                                    };
                                    let painter = ui.painter();
                                    painter.line_segment(
                                        [egui::pos2(x(-1.0_f64), y), egui::pos2(x(1.0_f64), y)],
                                        Stroke::new(
                                            1.0_f32,
                                            if p.dark {
                                                p.border
                                            } else {
                                                p.border.lerp_to_gamma(p.muted, 0.58_f32)
                                            },
                                        ),
                                    );
                                    painter.line_segment(
                                        [
                                            egui::pos2(x(0.0_f64), y - 4.0_f32),
                                            egui::pos2(x(0.0_f64), y + 4.0_f32),
                                        ],
                                        Stroke::new(1.0_f32, p.muted),
                                    );
                                    painter.line_segment(
                                        [egui::pos2(x(old), y), egui::pos2(x(val), y)],
                                        Stroke::new(
                                            2.0_f32,
                                            if reversed {
                                                p.ink(theme::ACCENT)
                                            } else {
                                                active_col
                                            },
                                        ),
                                    );
                                    painter.circle_stroke(
                                        egui::pos2(x(old), y),
                                        4.2_f32,
                                        Stroke::new(1.4_f32, cmp_col),
                                    );
                                    painter.circle_filled(
                                        egui::pos2(x(val), y),
                                        3.0_f32,
                                        active_col,
                                    );
                                    resp.on_hover_text(format!(
                                        "{}\nActive: {val:+.4}\nComparison: {old:+.4} (Δ {delta:+.4}){}",
                                        title(&axis.id),
                                        if reversed { "\n↔ Polarity reversal" } else { "" }
                                    ));
                                    ui.label(
                                        design::mono_bold(format!("{val:+.3}"), 11.5_f32)
                                            .color(active_col),
                                    );
                                    if delta.abs() >= 0.01_f64 {
                                        let tag = if reversed {
                                            format!("↔{delta:+.2}")
                                        } else {
                                            format!("{delta:+.2}")
                                        };
                                        ui.label(
                                            RichText::new(tag)
                                                .monospace()
                                                .size(10.0_f32)
                                                .color(if reversed {
                                                    p.ink(theme::ACCENT)
                                                } else {
                                                    p.muted
                                                }),
                                        );
                                    }
                                });
                            };

                        let mid = contract.outputs.len().div_ceil(2);
                        if ui.available_width() >= 640.0_f32 {
                            ui.columns(2, |cols| {
                                for axis in &contract.outputs[..mid] {
                                    paint_row(&mut cols[0], axis);
                                }
                                for axis in &contract.outputs[mid..] {
                                    paint_row(&mut cols[1], axis);
                                }
                            });
                        } else {
                            for axis in &contract.outputs {
                                paint_row(ui, axis);
                            }
                        }
                    });
            }
            ui.add_space(10.0_f32);
        };

        if split {
            let prev_clip_margin = ui.visuals().clip_rect_margin;
            ui.visuals_mut().clip_rect_margin = 0.0_f32;
            let scroll_out = egui::ScrollArea::vertical()
                .id_salt(scroll_id)
                .max_height((avail_h - 34.0_f32).max(200.0_f32))
                .show(ui, render_body);
            ui.visuals_mut().clip_rect_margin = prev_clip_margin;
            let overflows_bottom = scroll_out.state.offset.y
                + scroll_out.inner_rect.height()
                + 2.0_f32
                < scroll_out.content_size.y;
            let vp = scroll_out.inner_rect;
            if overflows_bottom && vp.is_finite() && vp.is_positive() {
                let fade_h = 28.0_f32.min(vp.height() * 0.35_f32);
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
                            p.canvas.r(),
                            p.canvas.g(),
                            p.canvas.b(),
                            0,
                        );
                        let bot_c = Color32::from_rgba_unmultiplied(
                            p.canvas.r(),
                            p.canvas.g(),
                            p.canvas.b(),
                            245,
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
        } else {
            ui.push_id(scroll_id, render_body);
        }

        if dirty {
            ui.data_mut(|d| d.insert_temp(synth_id, synth));
            // Single immediate frame update so the Left Mind Stage compass reflects the drag
            ui.ctx().request_repaint();
        }
    }
}
