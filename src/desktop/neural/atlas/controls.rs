//! Situation preset bar, spotlight selector, people picker, and live synth editor.
use super::super::{
    card, counted, design, excerpt, eyebrow, number, s, theme, title, FeatureContract, RichText,
    Stroke, Ui, TEAL,
};
use super::{Panel, Values};
use eframe::egui;
use serde_json::Value;

impl Panel {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn controls(
        &mut self,
        ui: &mut Ui,
        max_w: f32,
        contract: &FeatureContract,
        people: &[Value],
        persona_total: usize,
        evolved_total: usize,
        picker_label: &str,
    ) {
        let p = theme::palette(ui);
        ui.allocate_ui_with_layout(
            egui::vec2(max_w, 0.0_f32),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_max_width(max_w);
                card(ui)
                    .fill(p.panel)
                    .corner_radius(7)
                    .inner_margin(egui::Margin::symmetric(10, 5))
                    .show(ui, |ui| {
                        let inner_w = ui
                            .available_width()
                            .min((max_w - 20.0_f32).max(0.0_f32));
                        ui.set_width(inner_w);
                        ui.spacing_mut().item_spacing.y = 4.0_f32;

                let is_custom = self.decision.is_none()
                    && !SCENARIO_PRESETS
                        .iter()
                        .any(|preset| matches_preset(&self.inputs, preset.inputs));

                let draw_situation_presets = |ui: &mut Ui, panel: &mut Self| {
                    eyebrow(ui, "Situation");
                    if panel.decision.is_some() {
                        theme::badge(ui, "Recorded decision", theme::ACCENT);
                        if ui.small_button("Return to all unknown").clicked() {
                            panel.decision = None;
                            panel.inputs.clear();
                            panel.draft.clear();
                            panel.editing = false;
                            panel.user_selected_situation = true;
                            panel.auto_preset_label = None;
                        }
                    } else {
                        for preset in SCENARIO_PRESETS {
                            let active = panel.decision.is_none()
                                && matches_preset(&panel.inputs, preset.inputs);
                            let auto_note =
                                if active && panel.auto_preset_label == Some(preset.label) {
                                    "\nAuto-selected on open to reveal active E1 → E2 shifts (baseline had Δ 0.00). Click All unknown anytime to inspect baseline."
                                } else {
                                    ""
                                };
                            let hover = if preset.inputs.is_empty() {
                                format!("{}{auto_note}", preset.summary)
                            } else if is_checked_calm_slice(preset.inputs) {
                                format!(
                                    "Checked calm (all 0.00, known=1)\n{}{auto_note}",
                                    preset.summary
                                )
                            } else {
                                let detail = preset
                                    .inputs
                                    .iter()
                                    .map(|&(id, v)| {
                                        if v.abs() < 1e-6_f64 {
                                            format!("{} 0.00·k=1", title(id))
                                        } else {
                                            format!("{} {v:+.2}", title(id))
                                        }
                                    })
                                    .collect::<Vec<_>>()
                                    .join("  ·  ");
                                format!("{detail}\n{}{auto_note}", preset.summary)
                            };
                            if ui
                                .add(egui::Button::selectable(active, preset.label).small())
                                .on_hover_text(hover)
                                .clicked()
                            {
                                panel.decision = None;
                                panel.inputs = preset_values(preset.inputs);
                                panel.draft = panel.inputs.clone();
                                panel.editing = false;
                                panel.user_selected_situation = true;
                                panel.auto_preset_label = None;
                            }
                        }
                        if is_custom {
                            let custom_text = input_label(&panel.inputs);
                            theme::badge(ui, &excerpt(&custom_text, 34), TEAL);
                        }
                        let edit_label = if panel.editing {
                            "Close synth"
                        } else {
                            "Edit inputs…"
                        };
                        if ui.small_button(edit_label).clicked() {
                            panel.editing = !panel.editing;
                            panel.draft = panel.inputs.clone();
                        }
                    }
                };

                let summary_tone = if evolved_total > 0 { p.amber } else { p.muted };
                let ensemble_hover = if persona_total == 0 {
                    "No personas adopted in this workspace yet.".to_owned()
                } else {
                    format!(
                        "{} in this workspace · {} adopted an Epoch 2+ model",
                        counted(persona_total as u64, "persona", "personas"),
                        counted(evolved_total as u64, "persona has", "personas have")
                    )
                };
                let summary_text = if persona_total > 0 && evolved_total > 0 {
                    format!(
                        "{} evolved · {}",
                        number(evolved_total as u64),
                        counted(persona_total as u64, "persona", "personas")
                    )
                } else {
                    counted(persona_total as u64, "persona", "personas")
                };
                let focus_meaning = contract
                    .outputs
                    .get(self.focus)
                    .map(|a| a.meaning.as_str())
                    .unwrap_or("");
                let focus_name = contract
                    .outputs
                    .get(self.focus)
                    .map(|a| title(&a.id))
                    .unwrap_or_default();

                let combo_w = 114.0_f32.min((inner_w - 80.0_f32).max(76.0_f32));
                let measure_w = |ui: &Ui, text: egui::WidgetText, style: egui::TextStyle| -> f32 {
                    text.into_galley(ui, Some(egui::TextWrapMode::Extend), f32::INFINITY, style)
                        .size()
                        .x
                };
                let summary_w = measure_w(
                    ui,
                    RichText::new(summary_text.as_str())
                        .monospace()
                        .size(11.0_f32)
                        .into(),
                    egui::TextStyle::Body,
                ) + if evolved_total > 0 { 24.0_f32 } else { 16.0_f32 };
                let spotlight_lbl_w = measure_w(
                    ui,
                    RichText::new("Spotlight").small().into(),
                    egui::TextStyle::Small,
                );
                let focus_text_w =
                    measure_w(ui, focus_name.as_str().into(), egui::TextStyle::Button);
                let combo_exact_w = (focus_text_w
                    + ui.spacing().icon_spacing
                    + ui.spacing().icon_width
                    + 2.0_f32 * ui.spacing().button_padding.x)
                    .max(combo_w);
                let picker_w = measure_w(ui, picker_label.into(), egui::TextStyle::Button)
                    + 2.0_f32 * ui.spacing().button_padding.x
                    + 8.0_f32;
                let item_gap = 6.0_f32;
                let divider_w = 1.0_f32 + item_gap * 2.0_f32;
                let spotlight_pair_w = spotlight_lbl_w + item_gap + combo_exact_w;
                let spotlight_and_picker_w = spotlight_pair_w + item_gap + picker_w;
                let ensemble_group_w = summary_w + divider_w + spotlight_and_picker_w;

                let draw_ensemble_summary = |ui: &mut Ui| {
                    design::pill_tag(
                        ui,
                        summary_text.as_str(),
                        summary_tone,
                        true,
                        evolved_total > 0,
                    )
                    .on_hover_text(ensemble_hover.as_str());
                };

                let draw_spotlight_combo = |ui: &mut Ui, panel: &mut Self| {
                    egui::ComboBox::from_id_salt("output-axis")
                        .width(combo_w)
                        .selected_text(focus_name.as_str())
                        .show_ui(ui, |ui| {
                            for (index, axis) in contract.outputs.iter().enumerate() {
                                ui.selectable_value(&mut panel.focus, index, title(&axis.id))
                                    .on_hover_text(&axis.meaning);
                            }
                        })
                        .response
                        .on_hover_text(focus_meaning);
                };

                let draw_people_picker = |ui: &mut Ui, panel: &mut Self| {
                    egui::containers::menu::MenuButton::new(picker_label)
                        .config(
                            egui::containers::menu::MenuConfig::new()
                                .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside),
                        )
                        .ui(ui, |ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut panel.people_filter)
                                    .hint_text("Find name or ID")
                                    .desired_width(180.0_f32),
                            );
                            ui.horizontal(|ui| {
                                if ui.small_button("Show everyone").clicked() {
                                    panel.hidden.clear();
                                }
                                if ui.small_button("Clear selection").clicked() {
                                    panel.hidden.extend(
                                        people.iter().map(|pr| s(&pr["body"], "id").to_owned()),
                                    );
                                }
                            });
                            let find = panel.people_filter.to_lowercase();
                            egui::ScrollArea::vertical()
                                .id_salt("atlas-choose-people")
                                .max_height(240.0_f32)
                                .show(ui, |ui| {
                                    for person in people {
                                        let b = &person["body"];
                                        let id = s(b, "id");
                                        let name = s(b, "label");
                                        let label =
                                            if name.trim().is_empty() { id } else { name };
                                        if !find.is_empty()
                                            && !id.to_lowercase().contains(&find)
                                            && !label.to_lowercase().contains(&find)
                                        {
                                            continue;
                                        }
                                        ui.push_id(id, |ui| {
                                            let mut shown = !panel.hidden.contains(id);
                                            if ui
                                                .checkbox(&mut shown, label)
                                                .on_hover_text(id)
                                                .changed()
                                            {
                                                if shown {
                                                    panel.hidden.remove(id);
                                                } else {
                                                    panel.hidden.insert(id.into());
                                                }
                                            }
                                        });
                                    }
                                });
                        });
                };

                let mut placed_ensemble_inline = false;
                ui.horizontal_wrapped(|ui| {
                    let row_right = ui.max_rect().right();
                    ui.spacing_mut().item_spacing.x = item_gap;
                    ui.spacing_mut().interact_size.y = 20.0_f32;
                    draw_situation_presets(ui, self);
                    let remaining_w = (row_right - ui.cursor().left()).max(0.0_f32);
                    if remaining_w >= divider_w + ensemble_group_w + 16.0_f32 {
                        design::divider_v(ui, 15.0_f32);
                        draw_ensemble_summary(ui);
                        design::divider_v(ui, 14.0_f32);
                        ui.label(RichText::new("Spotlight").small().color(p.muted))
                            .on_hover_text(focus_meaning);
                        draw_spotlight_combo(ui, self);
                        draw_people_picker(ui, self);
                        placed_ensemble_inline = true;
                    }
                });
                if !placed_ensemble_inline {
                    ui.horizontal_wrapped(|ui| {
                        let row_right = ui.max_rect().right();
                        ui.spacing_mut().item_spacing.x = item_gap;
                        ui.spacing_mut().interact_size.y = 20.0_f32;
                        draw_ensemble_summary(ui);
                        if (row_right - ui.cursor().left())
                            < divider_w + spotlight_pair_w + 8.0_f32
                        {
                            ui.end_row();
                        } else {
                            design::divider_v(ui, 14.0_f32);
                        }
                        ui.label(RichText::new("Spotlight").small().color(p.muted))
                            .on_hover_text(focus_meaning);
                        draw_spotlight_combo(ui, self);
                        if (row_right - ui.cursor().left()) < picker_w + 8.0_f32 {
                            ui.end_row();
                        }
                        draw_people_picker(ui, self);
                    });
                }

                // Collapsible live Situation Synth fader bench (morphs constellation in real time)
                if self.editing && self.decision.is_none() && !contract.inputs.is_empty() {
                    ui.add_space(4.0_f32);
                    design::divider_h(ui);
                    ui.add_space(4.0_f32);
                    let input_axis = self
                        .input_axis
                        .min(contract.inputs.len().saturating_sub(1));
                    self.input_axis = input_axis;
                    let mut live_changed = false;

                    if !self.draft.is_empty() {
                        let mut remove_key: Option<String> = None;
                        let mut focus_key: Option<String> = None;
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 4.0_f32);
                            for (key_id, &val) in &self.draft {
                                let tone = if val < 0.0_f64 { theme::ACCENT } else { TEAL };
                                let chip_fill = p.wash(tone);
                                let chip_ink = p.ink_on(tone, chip_fill);
                                let chip_border = p.border_for(tone);
                                let chip_name = title(key_id);
                                let is_editing = contract
                                    .inputs
                                    .get(self.input_axis)
                                    .is_some_and(|a| a.id == *key_id);
                                egui::Frame::new()
                                    .fill(chip_fill)
                                    .stroke(Stroke::new(
                                        if is_editing { 1.25_f32 } else { 0.85_f32 },
                                        if is_editing { chip_ink } else { chip_border },
                                    ))
                                    .corner_radius(6)
                                    .inner_margin(egui::Margin::symmetric(7, 2))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing.x = 5.0_f32;
                                            let lbl_resp = ui
                                                .add(
                                                    egui::Label::new(
                                                        design::mono_bold(
                                                            format!("{chip_name} {val:+.2}"),
                                                            11.0_f32,
                                                        )
                                                        .color(chip_ink),
                                                    )
                                                    .wrap_mode(egui::TextWrapMode::Extend)
                                                    .selectable(false)
                                                    .sense(egui::Sense::click()),
                                                )
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .on_hover_text(format!(
                                                    "Edit {chip_name} ({val:+.2})"
                                                ));
                                            if lbl_resp.clicked() {
                                                focus_key = Some(key_id.clone());
                                            }
                                            let rm_resp = ui
                                                .add(
                                                    egui::Label::new(
                                                        design::semibold("×", 12.0_f32)
                                                            .color(chip_ink),
                                                    )
                                                    .wrap_mode(egui::TextWrapMode::Extend)
                                                    .selectable(false)
                                                    .sense(egui::Sense::click()),
                                                )
                                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                                .on_hover_text(format!(
                                                    "Remove {chip_name} (mark unknown)"
                                                ));
                                            if rm_resp.clicked() {
                                                remove_key = Some(key_id.clone());
                                            }
                                        });
                                    });
                            }
                        });
                        if let Some(key_id) = focus_key {
                            if let Some(pos) =
                                contract.inputs.iter().position(|a| a.id == key_id)
                            {
                                self.input_axis = pos;
                            }
                        }
                        if let Some(key_id) = remove_key {
                            self.draft.remove(&key_id);
                            live_changed = true;
                        }
                        ui.add_space(5.0_f32);
                    }

                    let axis = &contract.inputs[self.input_axis];
                    let id = axis.id.clone();
                    let axis_name = title(&id);
                    let axis_meaning = axis.meaning.clone();
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0_f32;
                        egui::ComboBox::from_id_salt("input-axis")
                            .selected_text(&axis_name)
                            .show_ui(ui, |ui| {
                                for (index, item) in contract.inputs.iter().enumerate() {
                                    let suffix = self
                                        .draft
                                        .get(&item.id)
                                        .map(|v| format!(" ({v:+.2})"))
                                        .unwrap_or_default();
                                    ui.selectable_value(
                                        &mut self.input_axis,
                                        index,
                                        format!("{}{suffix}", title(&item.id)),
                                    )
                                    .on_hover_text(&item.meaning);
                                }
                            });
                        if self.draft.contains_key(&id) {
                            if ui
                                .small_button("Mark unknown")
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.draft.remove(&id);
                                live_changed = true;
                            }
                        } else if ui
                            .small_button("Set 0.00")
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.draft.insert(id.clone(), 0.0_f64);
                            live_changed = true;
                        }
                        if !self.draft.is_empty()
                            && ui
                                .small_button("Reset baseline")
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                        {
                            self.draft.clear();
                            live_changed = true;
                        }
                        ui.small(
                            RichText::new(if self.draft.is_empty() {
                                "Live · baseline (all unknown)".to_owned()
                            } else {
                                format!(
                                    "Live · {} active",
                                    counted(self.draft.len() as u64, "input", "inputs")
                                )
                            })
                            .color(p.muted),
                        );
                    });
                    ui.add_space(4.0_f32);
                    let mut fader_val = self.draft.get(&id).map(|&v| v as f32);
                    let fader_tone = if fader_val.is_some_and(|v| v < 0.0_f32) {
                        theme::ACCENT
                    } else {
                        TEAL
                    };
                    if design::bipolar_fader(
                        ui,
                        ("atlas-input-fader", id.as_str()),
                        &mut fader_val,
                        &axis_name,
                        fader_tone,
                    ) {
                        match fader_val {
                            Some(v) => {
                                self.draft.insert(id.clone(), f64::from(v));
                            }
                            None => {
                                self.draft.remove(&id);
                            }
                        }
                        live_changed = true;
                    }
                    ui.small(&axis_meaning);
                    if live_changed {
                        self.inputs = self.draft.clone();
                        self.user_selected_situation = true;
                        self.auto_preset_label = None;
                    }
                }
                    });
            },
        );
    }
}

pub(super) struct ScenarioPreset {
    pub(super) label: &'static str,
    summary: &'static str,
    pub(super) inputs: &'static [(&'static str, f64)],
}

const CHECKED_CALM_INPUTS: &[(&str, f64)] = &[
    ("uncertainty", 0.0_f64),
    ("ambiguity", 0.0_f64),
    ("novelty", 0.0_f64),
    ("evidence_conflict", 0.0_f64),
    ("consequence", 0.0_f64),
    ("reversibility", 0.0_f64),
    ("urgency", 0.0_f64),
    ("peer_relevance", 0.0_f64),
    ("obligation_gap", 0.0_f64),
    ("feasible_work", 0.0_f64),
    ("progress", 0.0_f64),
    ("repetition", 0.0_f64),
    ("integration_gap", 0.0_f64),
    ("social_opportunity", 0.0_f64),
    ("criticism", 0.0_f64),
    ("valence", 0.0_f64),
    ("arousal", 0.0_f64),
    ("dominance", 0.0_f64),
];

fn is_checked_calm_slice(items: &[(&str, f64)]) -> bool {
    items.len() == CHECKED_CALM_INPUTS.len() && items.iter().all(|&(_, v)| v.abs() < 1e-6_f64)
}

pub(super) const SCENARIO_PRESETS: &[ScenarioPreset] = &[
    ScenarioPreset {
        label: "All unknown",
        summary: "Baseline · every situational input left untested (known=0)",
        inputs: &[],
    },
    ScenarioPreset {
        label: "Checked calm (0.00)",
        summary: "All 18 situational & VAD channels explicitly evaluated at 0.00 (known=1) — reveals .known-wired models vs untested baseline",
        inputs: CHECKED_CALM_INPUTS,
    },
    ScenarioPreset {
        label: "Uncertainty + stakes",
        summary: "High epistemic uncertainty with major consequence — canonical diagnostic probe for uncertainty-wired evolution",
        inputs: &[("uncertainty", 0.85_f64), ("consequence", 0.85_f64)],
    },
    ScenarioPreset {
        label: "High ambiguity + consequence",
        summary: "Unclear brief with high stakes — reveals nonlinear contextual character evolution",
        inputs: &[("ambiguity", 0.85_f64), ("consequence", 0.85_f64)],
    },
    ScenarioPreset {
        label: "Evidence conflict + criticism",
        summary: "Conflicting findings and contrary peer feedback",
        inputs: &[("evidence_conflict", 0.80_f64), ("criticism", 0.70_f64)],
    },
    ScenarioPreset {
        label: "Urgency + peer relevance",
        summary: "Time-pressured step where an available peer can help",
        inputs: &[("urgency", 0.80_f64), ("peer_relevance", 0.80_f64)],
    },
    ScenarioPreset {
        label: "Tense affect (VAD)",
        summary: "Unpleasant, high-arousal, low-control affective state — probes VAD-wired models",
        inputs: &[
            ("valence", -0.60_f64),
            ("arousal", 0.80_f64),
            ("dominance", -0.40_f64),
        ],
    },
];

pub(super) fn preset_values(items: &[(&str, f64)]) -> Values {
    items.iter().map(|&(k, v)| (k.to_owned(), v)).collect()
}

fn matches_preset(values: &Values, items: &[(&str, f64)]) -> bool {
    values.len() == items.len()
        && items
            .iter()
            .all(|&(k, v)| values.get(k).is_some_and(|x| (*x - v).abs() < 1e-6_f64))
}

pub(super) fn input_label(values: &Values) -> String {
    if values.is_empty() {
        return "All inputs unknown".into();
    }
    if matches_preset(values, CHECKED_CALM_INPUTS) {
        return "Checked calm (all 0.00, known=1)".into();
    }
    values
        .iter()
        .map(|(id, value)| {
            if value.abs() < 1e-6_f64 {
                format!("{} 0.00·k=1", title(id))
            } else {
                format!("{} {value:+.2}", title(id))
            }
        })
        .collect::<Vec<_>>()
        .join("  ·  ")
}
