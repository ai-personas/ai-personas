use super::super::character;
use super::super::radar::{
    layout_radar_perimeter_labels, radar_axis_code, radar_dir, RADAR_ZERO_RATIO,
};
use super::*;
use ai_personas::{neural::protocol::PersonaOrigin, persona_model::ModelPackage};
use model::{Entry, Epoch, Profile, Reading};

const VAD_ROSE: Color32 = Color32::from_rgb(219, 134, 158);

/// Extract per-channel finite `[valence, arousal, dominance]` from contextual probe inputs,
/// preserving partial 1–2 channel appraisals (`Some(v)` vs `None`).
fn probe_vad_partial(inputs: &Values) -> Option<[Option<f32>; 3]> {
    let read = |key: &str| {
        inputs
            .get(key)
            .copied()
            .filter(|v| v.is_finite())
            .map(|v| (v as f32).clamp(-1.0_f32, 1.0_f32))
    };
    let channels = [read("valence"), read("arousal"), read("dominance")];
    channels.iter().any(Option::is_some).then_some(channels)
}

/// Extract `[valence, arousal, dominance]` from contextual probe inputs for sigils,
/// supporting partial 1–2 channel appraisals (unobserved channels default to `0.0`).
fn probe_vad(inputs: &Values) -> Option<[f32; 3]> {
    let [v, a, d] = probe_vad_partial(inputs)?;
    Some([v.unwrap_or(0.0_f32), a.unwrap_or(0.0_f32), d.unwrap_or(0.0_f32)])
}

#[derive(Clone)]
pub(super) struct ArchSummary {
    hidden_units: usize,
    params: usize,
    bias_params: usize,
    direct_params: usize,
    hidden_params: usize,
    vad_axes: Vec<&'static str>,
    vad_outputs: usize,
}

impl ArchSummary {
    pub(super) fn from_package(pkg: &ModelPackage, contract: &FeatureContract) -> Self {
        let mut params = 0usize;
        let mut bias_params = 0usize;
        let mut direct_params = 0usize;
        let mut hidden_params = 0usize;
        for p in &pkg.parameters {
            if p.value == 0.0_f64 || !p.value.is_finite() {
                continue;
            }
            params += 1;
            match p.tensor {
                Tensor::Bias => bias_params += 1,
                Tensor::Direct => direct_params += 1,
                Tensor::Hidden | Tensor::HiddenBias | Tensor::Output => hidden_params += 1,
            }
        }
        let mut vad_axes = Vec::new();
        let mut vad_out_set: BTreeSet<String> = BTreeSet::new();
        if let Ok(connections) = pkg.appraisal_connections(contract) {
            for axis in ["valence", "arousal", "dominance"] {
                if let Some(outs) = connections.get(axis).filter(|s| !s.is_empty()) {
                    vad_axes.push(axis);
                    vad_out_set.extend(outs.iter().cloned());
                }
            }
        } else {
            let mut live_hidden = BTreeSet::new();
            for p in &pkg.parameters {
                if p.tensor == Tensor::Output && p.value != 0.0_f64 && p.value.is_finite() {
                    live_hidden.insert(p.column);
                }
            }
            let mut present = [false; 3];
            for p in &pkg.parameters {
                if p.value == 0.0_f64 || !p.value.is_finite() {
                    continue;
                }
                let wired_to_output = match p.tensor {
                    Tensor::Direct => true,
                    Tensor::Hidden => live_hidden.contains(&p.row),
                    _ => false,
                };
                if wired_to_output {
                    if let Some(input_axis) = contract.inputs.get(p.column / 2) {
                        match input_axis.id.as_str() {
                            "valence" => present[0] = true,
                            "arousal" => present[1] = true,
                            "dominance" => present[2] = true,
                            _ => {}
                        }
                    }
                }
            }
            for (axis, wired) in ["valence", "arousal", "dominance"].into_iter().zip(present) {
                if wired {
                    vad_axes.push(axis);
                }
            }
        }
        Self {
            hidden_units: pkg.hidden_units,
            params,
            bias_params,
            direct_params,
            hidden_params,
            vad_axes,
            vad_outputs: vad_out_set.len(),
        }
    }
}

fn has_distinct_e1_baseline(epochs: &[Epoch], first: &Epoch, chosen: &Epoch) -> bool {
    epochs.len() > 1
        && chosen.epoch > first.epoch
        && first.numerical != chosen.numerical
        && !first.inclinations.is_empty()
}

fn sigil_axes(inclinations: &Values) -> Option<[f32; 12]> {
    if inclinations.is_empty() {
        return None;
    }
    let mut out = [0.0_f32; 12];
    for (slot, axis) in out.iter_mut().zip(design::CANONICAL_AXES.iter()) {
        if let Some(val) = inclinations.get(*axis).copied().filter(|v| v.is_finite()) {
            *slot = (val as f32).clamp(-1.0_f32, 1.0_f32);
        }
    }
    Some(out)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn show(
    ui: &mut Ui,
    entry: &Entry,
    fallback_label: Option<&str>,
    hue: Color32,
    contract: &FeatureContract,
    arch_by_package: &BTreeMap<String, ArchSummary>,
    probe_inputs: &Values,
    focus: &mut usize,
    mut pinned: Option<u64>,
    source: Option<&model::Recorded>,
    persona_origin: Option<&PersonaOrigin>,
    pair_spotlight: Option<bool>,
    hover_highlight: bool,
) -> (Option<u64>, Option<Action>, bool) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let ink = p.ink(hue);
    let mut action = None;

    let mut frame = card(ui)
        .corner_radius(10)
        .inner_margin(egui::Margin::symmetric(12, 8));
    if hover_highlight || pair_spotlight == Some(true) {
        frame = frame.stroke(Stroke::new(
            1.4_f32,
            ink.gamma_multiply(if dark { 0.82_f32 } else { 0.72_f32 }),
        ));
    } else if pair_spotlight == Some(false) {
        frame = frame.stroke(Stroke::new(
            0.85_f32,
            p.border.gamma_multiply(0.55_f32),
        ));
    }
    let mut prepared = frame.begin(ui);
    let body_painter = prepared.content_ui.painter().clone();
    let wash_slot = body_painter.add(egui::Shape::Noop);

    (|ui: &mut Ui| {
        ui.set_min_width(ui.available_width());
        let (profile, epochs) = match &entry.reading {
            Reading::Available { profile, epochs } => (profile, epochs.as_slice()),
            Reading::Pending { profile } => (profile, &[][..]),
            Reading::Unavailable { reason } => {
                let display_name = fallback_label
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(entry.owner.as_str());
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0_f32;
                    let (mark_rect, mark_resp) =
                        ui.allocate_exact_size(egui::vec2(34.0_f32, 34.0_f32), egui::Sense::click());
                    let spec = design::PersonaSigilSpec::seeded(&entry.owner);
                    design::persona_sigil(ui, mark_rect, display_name, hue, &spec);
                    if mark_resp
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text(format!("Open {display_name} profile"))
                        .clicked()
                    {
                        action = Some(Action::Profile(entry.owner.clone()));
                    }
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 0.0_f32;
                        ui.add(
                            egui::Label::new(
                                design::safe_display(display_name, 24.0_f32, ink),
                            )
                            .wrap(),
                        );
                        if !display_name.eq_ignore_ascii_case(&entry.owner) {
                            ui.label(
                                RichText::new(&entry.owner)
                                    .monospace()
                                    .size(10.0_f32)
                                    .color(p.muted),
                            );
                        }
                    });
                });
                ui.add_space(6.0_f32);
                design::state_card(
                    ui,
                    design::StateKind::Error,
                    "Character history unreadable",
                    "This persona's retained record could not be verified for Atlas comparison.",
                    |ui| {
                        if ui
                            .small_button("Open profile")
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            action = Some(Action::Profile(entry.owner.clone()));
                        }
                        if ui
                            .small_button("Retry")
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .clicked()
                        {
                            action = Some(Action::Retry);
                        }
                    },
                );
                if !reason.trim().is_empty() {
                    ui.add_space(4.0_f32);
                    egui::CollapsingHeader::new(
                        RichText::new("Technical detail")
                            .size(11.0_f32)
                            .color(p.muted),
                    )
                    .id_salt(("atlas-unavail-detail", &entry.owner))
                    .default_open(false)
                    .show(ui, |ui| {
                        egui::Frame::new()
                            .fill(p.field)
                            .stroke(Stroke::new(0.85_f32, p.border))
                            .corner_radius(5)
                            .inner_margin(egui::Margin::symmetric(8, 5))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width());
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(reason.as_str())
                                            .monospace()
                                            .size(10.5_f32)
                                            .color(p.muted),
                                    )
                                    .wrap(),
                                );
                                ui.add_space(3.0_f32);
                                if ui
                                    .small_button("Copy diagnostic")
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                                {
                                    ui.ctx().copy_text(reason.clone());
                                }
                            });
                    });
                }
                return;
            }
        };

        let first_and_active = epochs.first().zip(epochs.last());
        let chosen_opt = first_and_active.map(|(_, active)| {
            pinned
                .and_then(|number| epochs.iter().find(|e| e.epoch == number))
                .unwrap_or(active)
        });

        // 1. Editorial Masthead: Optical Persona Sigil + Editorial Name + Painted Epoch Ring Badge
        let display_name = if !profile.label.trim().is_empty() {
            profile.label.as_str()
        } else {
            fallback_label
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(entry.owner.as_str())
        };
        let render_identity = |ui: &mut Ui, action: &mut Option<Action>| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0_f32;
                let (mark_rect, mark_resp) =
                    ui.allocate_exact_size(egui::vec2(34.0_f32, 34.0_f32), egui::Sense::click());
                let mut spec = design::PersonaSigilSpec::seeded(&entry.owner);
                spec.vad = probe_vad(probe_inputs);
                if !probe_inputs.is_empty() {
                    spec.contextual = true;
                }
                if let Some(chosen) = chosen_opt {
                    spec.inclinations = sigil_axes(&chosen.inclinations);
                    spec.epoch = chosen.epoch;
                    if let Some((first, _)) = first_and_active {
                        if has_distinct_e1_baseline(epochs, first, chosen) {
                            spec.baseline = sigil_axes(&first.inclinations);
                            spec.contextual = true;
                        }
                    }
                } else {
                    spec = spec.into_medallion();
                }
                design::persona_sigil(ui, mark_rect, display_name, hue, &spec);
                if mark_resp
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(format!("Open {display_name} profile ({})", entry.owner))
                    .clicked()
                {
                    *action = Some(Action::Profile(entry.owner.clone()));
                }
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0_f32;
                    ui.add(
                        egui::Label::new(design::safe_display(display_name, 24.0_f32, ink))
                            .wrap(),
                    );
                    if !display_name.eq_ignore_ascii_case(&entry.owner) {
                        ui.label(
                            RichText::new(&entry.owner)
                                .monospace()
                                .size(10.0_f32)
                                .color(p.muted),
                        );
                    }
                });
            });
        };

        if let (Some((first, active)), Some(chosen)) = (first_and_active, chosen_opt) {
            if ui.available_width() >= 320.0_f32 {
                egui::Sides::new()
                    .height(44.0_f32)
                    .shrink_left()
                    .spacing(8.0_f32)
                    .show(
                        ui,
                        |ui| render_identity(ui, &mut action),
                        |ui| {
                            epoch_ring_badge(
                                ui,
                                epochs,
                                first,
                                active,
                                chosen,
                                hue,
                                &mut pinned,
                            );
                        },
                    );
            } else {
                render_identity(ui, &mut action);
                ui.add_space(4.0_f32);
                epoch_ring_badge(ui, epochs, first, active, chosen, hue, &mut pinned);
            }
        } else if ui.available_width() >= 320.0_f32 {
            egui::Sides::new()
                .height(44.0_f32)
                .shrink_left()
                .spacing(8.0_f32)
                .show(
                    ui,
                    |ui| render_identity(ui, &mut action),
                    |ui| {
                        design::pill_tag(ui, "E0 · BEHIND CURTAIN", p.muted, true, false);
                    },
                );
        } else {
            render_identity(ui, &mut action);
            ui.add_space(4.0_f32);
            design::pill_tag(ui, "E0 · BEHIND CURTAIN", p.muted, true, false);
        }

        let Some((first, active)) = first_and_active else {
            ui.add_space(6.0_f32);
            design::state_card(
                ui,
                design::StateKind::Empty,
                "Awaiting first adoption",
                "A starting profile is not a numerical model.",
                |_| {},
            );
            ui.add_space(6.0_f32);
            origin(ui, profile, 0, persona_origin, &mut action);
            return;
        };
        let chosen = pinned
            .and_then(|number| epochs.iter().find(|e| e.epoch == number))
            .unwrap_or(active);
        let show_e1_baseline = has_distinct_e1_baseline(epochs, first, chosen);

        if let Some(source) = source {
            ui.add_space(3.0_f32);
            let supplied = source.owner == entry.owner
                && source.epoch == chosen.epoch
                && source.package == chosen.package;
            if supplied {
                theme::badge(ui, "Supplied to the recorded decision", hue);
            } else {
                ui.small(RichText::new("Local comparison · not supplied").color(p.muted));
            }
        }

        let focus_max = contract.outputs.len().saturating_sub(1);
        *focus = (*focus).min(focus_max);
        let arch = arch_by_package.get(&chosen.package);

        // 2. Horizontal Dual-Stage Specimen Centerpiece (>= 380px fits 2-up inside tool_sheet)
        ui.add_space(4.0_f32);
        let avail = ui.available_width();
        let draw_medallion_col = |ui: &mut Ui, focus: &mut usize| -> Option<usize> {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 1.0_f32;
                let hovered_spoke = paint_specimen_radar_emblem(
                    ui,
                    contract,
                    first,
                    chosen,
                    show_e1_baseline,
                    ink,
                    focus,
                );
                ui.allocate_ui_with_layout(
                    egui::vec2(146.0_f32, 15.0_f32),
                    egui::Layout::centered_and_justified(egui::Direction::LeftToRight),
                    |ui| {
                        if show_e1_baseline {
                            ui.label(
                                RichText::new(format!("E{} ○  E{} ●", first.epoch, chosen.epoch))
                                    .monospace()
                                    .size(10.0_f32)
                                    .color(p.muted),
                            );
                        } else {
                            ui.label(
                                RichText::new(format!("E{} ● · −1 .. +1", chosen.epoch))
                                    .monospace()
                                    .size(10.0_f32)
                                    .color(p.muted),
                            );
                        }
                    },
                );
                hovered_spoke
            })
            .inner
        };
        let draw_stage_right = |ui: &mut Ui, focus: &mut usize, side_by_side: bool| {
            if epochs.len() > 1 && chosen.epoch > first.epoch {
                evolution_delta_strip(ui, contract, first, chosen, side_by_side, focus);
            } else {
                origin_poles_strip(ui, contract, chosen, side_by_side, focus);
            }
        };

        let mut radar_hover: Option<usize> = None;
        if avail >= 380.0_f32 {
            let gap = 11.0_f32;
            let left_w = 146.0_f32;
            let right_w = (avail - left_w - gap).max(170.0_f32);
            let prev_x = ui.spacing().item_spacing.x;
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                ui.vertical(|ui| {
                    ui.set_width(left_w);
                    ui.spacing_mut().item_spacing.x = prev_x;
                    radar_hover = draw_medallion_col(ui, focus);
                });
                ui.vertical(|ui| {
                    ui.set_width(right_w);
                    ui.spacing_mut().item_spacing.x = prev_x;
                    draw_stage_right(ui, focus, true);
                });
            });
        } else {
            ui.horizontal(|ui| {
                let pad = ((avail - 146.0_f32) * 0.5_f32).max(0.0_f32);
                if pad > 0.0_f32 {
                    ui.add_space(pad);
                }
                radar_hover = draw_medallion_col(ui, focus);
            });
            ui.add_space(4.0_f32);
            draw_stage_right(ui, focus, false);
        }

        // 3. Recessed Neural Anatomy Strip with framed arch_pill badges
        if let Some(arch) = arch {
            ui.add_space(4.0_f32);
            neural_anatomy_strip(ui, chosen.epoch, arch, hue);
        }

        // 4. Calibrated 50px 12-Axis Inclination Stem Ribbon + Live Hover / Spotlight Footer
        ui.add_space(4.0_f32);
        let ribbon_hover = chart(ui, contract, first, chosen, show_e1_baseline, ink, focus);
        ui.add_space(4.0_f32);

        let live_hover = ribbon_hover.or(radar_hover);
        let readout_idx = live_hover.unwrap_or(*focus);
        if let Some(axis) = contract.outputs.get(readout_idx) {
            let v_first_opt = first
                .inclinations
                .get(&axis.id)
                .copied()
                .filter(|v| v.is_finite());
            let v_chosen_opt = chosen
                .inclinations
                .get(&axis.id)
                .copied()
                .filter(|v| v.is_finite());
            let delta_opt = v_first_opt.zip(v_chosen_opt).map(|(a, b)| b - a);
            let status_note = model_status_note(first, chosen);
            let is_live_preview = live_hover.is_some();

            let render_focus_readout = |ui: &mut Ui| {
                ui.spacing_mut().interact_size.y = 20.0_f32;
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0_f32;
                    let name_col = if is_live_preview {
                        p.ink(theme::ACCENT)
                    } else {
                        p.text
                    };
                    ui.label(design::semibold(title(&axis.id), 12.5_f32).color(name_col))
                        .on_hover_text(format!("{}\n{status_note}", axis.meaning));
                    if show_e1_baseline {
                        let first_str = v_first_opt
                            .map(|v| format!("{v:+.3}"))
                            .unwrap_or_else(|| "—".to_owned());
                        let chosen_str = v_chosen_opt
                            .map(|v| format!("{v:+.3}"))
                            .unwrap_or_else(|| "—".to_owned());
                        ui.label(
                            RichText::new(format!("{first_str} → {chosen_str}"))
                                .monospace()
                                .size(11.5_f32)
                                .color(p.muted),
                        )
                        .on_hover_text(status_note);
                        if let (Some(v_first), Some(v_chosen), Some(delta)) =
                            (v_first_opt, v_chosen_opt, delta_opt)
                        {
                            if delta.is_finite() && delta.abs() >= 1e-4_f64 {
                                if v_first * v_chosen < 0.0_f64 {
                                    arch_pill(
                                        ui,
                                        &format!("{delta:+.2} ↔"),
                                        p.amber,
                                        true,
                                        format!(
                                            "Polarity reversal · E{}: {v_first:+.3} → E{}: {v_chosen:+.3}",
                                            first.epoch, chosen.epoch
                                        ),
                                    );
                                } else {
                                    let tone = if delta >= 0.0_f64 {
                                        TEAL
                                    } else {
                                        theme::ACCENT
                                    };
                                    arch_pill(
                                        ui,
                                        &format!("{delta:+.2}"),
                                        tone,
                                        false,
                                        format!(
                                            "E{}: {v_first:+.3} → E{}: {v_chosen:+.3}",
                                            first.epoch, chosen.epoch
                                        ),
                                    );
                                }
                            }
                        }
                    } else {
                        let chosen_str = v_chosen_opt
                            .map(|v| format!("{v:+.3}"))
                            .unwrap_or_else(|| "—".to_owned());
                        ui.label(design::mono_bold(chosen_str, 11.5_f32).color(ink))
                        .on_hover_text(status_note);
                        ui.label(
                            RichText::new(if chosen.epoch > first.epoch {
                                if first.package == chosen.package {
                                    "· same package as E1"
                                } else {
                                    "· same weights as E1 (metadata rewrap)"
                                }
                            } else {
                                "· first model"
                            })
                            .size(11.0_f32)
                            .color(p.muted),
                        );
                    }
                });
            };

            let render_inspect_btn = |ui: &mut Ui, action: &mut Option<Action>| {
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("Inspect decisions →").size(theme::SMALL_TEXT),
                        )
                        .wrap_mode(egui::TextWrapMode::Extend),
                    )
                    .on_hover_text("Open the actual inputs and choices for this exact generation")
                    .clicked()
                {
                    *action = Some(Action::Generation(
                        entry.owner.clone(),
                        chosen.change.clone(),
                    ));
                }
            };

            if ui.available_width() >= 420.0_f32 {
                egui::Sides::new()
                    .height(22.0_f32)
                    .shrink_left()
                    .spacing(8.0_f32)
                    .show(
                        ui,
                        render_focus_readout,
                        |ui| render_inspect_btn(ui, &mut action),
                    );
            } else {
                render_focus_readout(ui);
                ui.add_space(4.0_f32);
                render_inspect_btn(ui, &mut action);
            }
        }

        ui.add_space(3.0_f32);
        ui.collapsing("Model & origin", |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    design::semibold(
                        format!("Epoch {} · {}", chosen.epoch, title(&chosen.kind)),
                        14.0_f32,
                    )
                    .color(p.text),
                );
                if let Some(orig) = persona_origin {
                    character::paint_persona_origin_badge(ui, orig, chosen.epoch, p);
                }
            });
            ui.small(RichText::new(model_status_note(first, chosen)).color(p.muted));
            let shifted_axes = if chosen.epoch > first.epoch && first.numerical != chosen.numerical
            {
                contract
                    .outputs
                    .iter()
                    .filter(|ax| {
                        first
                            .inclinations
                            .get(&ax.id)
                            .zip(chosen.inclinations.get(&ax.id))
                            .is_some_and(|(a, b)| (b - a).abs() >= 1e-4_f64)
                    })
                    .count()
            } else {
                0
            };
            let (out_diff_lbl, out_diff_tone, out_extra) = if chosen.epoch == first.epoch {
                (
                    "Out Δ E1 origin".to_owned(),
                    p.muted,
                    Some("Epoch 1 origin model; output values depend on the active probe situation."),
                )
            } else if first.numerical == chosen.numerical {
                (
                    "Out Δ 0 · identical weights".to_owned(),
                    p.amber,
                    Some("Wrapper hash differs from E1 only if metadata/intent changed; canonical weights are identical."),
                )
            } else if shifted_axes > 0 {
                (
                    format!("Out Δ {shifted_axes}/{} vs E1", contract.outputs.len()),
                    TEAL,
                    None,
                )
            } else if probe_inputs.is_empty() {
                (
                    "Out Δ 0 at all-unknown baseline".to_owned(),
                    p.amber,
                    Some("Weights differ from E1, but all probe inputs are unknown (0.00, known=0). Pick a situational preset to inspect input-driven shifts."),
                )
            } else {
                (
                    "Out Δ 0 on this situation".to_owned(),
                    p.muted,
                    Some("Weights differ from E1, though outputs agree on this specific situational probe."),
                )
            };
            ui.add_space(3.0_f32);
            character::paint_identity_triptych(
                ui,
                &chosen.package,
                Some(&chosen.numerical),
                &out_diff_lbl,
                out_diff_tone,
                out_extra,
                p,
            );
            ui.add_space(3.0_f32);
            if !chosen.reason.trim().is_empty() {
                document::message_markdown(ui, &chosen.reason);
            }
            ui.horizontal_wrapped(|ui| {
                for (label, exact) in [
                    ("Adoption decision", &chosen.decision),
                    ("Package", &chosen.package),
                ] {
                    if ui.link(label).on_hover_text(exact).clicked() {
                        action = Some(Action::Inspect(exact.clone()));
                    }
                }
            });
            origin(ui, profile, chosen.epoch, persona_origin, &mut action);
            if ui.button("Open persona profile").clicked() {
                action = Some(Action::Profile(entry.owner.clone()));
            }
        });
        ui.collapsing("All inclinations", |ui| {
            egui::Grid::new("inclinations")
                .min_col_width(0.0_f32)
                .spacing([8.0_f32, 3.0_f32])
                .striped(true)
                .show(ui, |ui| {
                    ui.small("Inclination");
                    ui.small("−1 … +1");
                    if show_e1_baseline {
                        ui.small(format!("E{}", first.epoch));
                    }
                    ui.small(format!("E{}", chosen.epoch));
                    ui.end_row();
                    for axis in &contract.outputs {
                        ui.small(title(&axis.id)).on_hover_text(&axis.meaning);
                        let v_first_opt = first
                            .inclinations
                            .get(&axis.id)
                            .copied()
                            .filter(|v| v.is_finite());
                        let v_chosen_opt = chosen
                            .inclinations
                            .get(&axis.id)
                            .copied()
                            .filter(|v| v.is_finite());
                        paint_inclination_micro_bar(
                            ui,
                            v_chosen_opt,
                            if show_e1_baseline { v_first_opt } else { None },
                            p,
                            dark,
                        );
                        if show_e1_baseline {
                            match v_first_opt {
                                Some(v_first) => {
                                    ui.label(
                                        RichText::new(format!("{v_first:+.3}")).monospace().small(),
                                    )
                                    .on_hover_text(v_first.to_string());
                                }
                                None => {
                                    ui.label(
                                        RichText::new("—").monospace().small().color(p.muted),
                                    );
                                }
                            }
                        }
                        match (v_first_opt, v_chosen_opt) {
                            (Some(v_first), Some(v_chosen))
                                if show_e1_baseline
                                    && v_first * v_chosen < 0.0_f64
                                    && (v_chosen - v_first).abs() >= 1e-4_f64 =>
                            {
                                ui.label(
                                    design::mono_bold(
                                        format!("{v_chosen:+.3} ↔"),
                                        theme::SMALL_TEXT,
                                    )
                                    .color(p.ink(p.amber)),
                                )
                                .on_hover_text(format!(
                                    "Polarity reversal: {v_first:+.6} → {v_chosen:+.6}"
                                ));
                            }
                            (_, Some(v_chosen)) => {
                                ui.label(
                                    RichText::new(format!("{v_chosen:+.3}")).monospace().small(),
                                )
                                .on_hover_text(v_chosen.to_string());
                            }
                            (_, None) => {
                                ui.label(RichText::new("—").monospace().small().color(p.muted));
                            }
                        }
                        ui.end_row();
                    }
                });
        });
    })(&mut prepared.content_ui);

    let card_rect = prepared.end(ui).rect;
    let hovered = ui.rect_contains_pointer(card_rect);
    let crest_ink = if pair_spotlight == Some(false) && !hover_highlight {
        ink.gamma_multiply(0.42_f32)
    } else {
        ink
    };
    let chrome_accent = (hover_highlight || pair_spotlight != Some(false)).then_some(hue);
    paint_archival_crest(
        ui.painter(),
        &body_painter,
        wash_slot,
        card_rect,
        crest_ink,
        chrome_accent,
        p,
        dark,
    );
    (pinned, action, hovered)
}

fn model_status_note(first: &Epoch, chosen: &Epoch) -> &'static str {
    if chosen.epoch == first.epoch {
        "First model on this input"
    } else if first.package == chosen.package {
        "Back at the first package"
    } else if first.numerical == chosen.numerical {
        "Different wrapper hash · identical weight digest"
    } else if first.inclinations == chosen.inclinations {
        "Changed weight digest · same outputs here"
    } else {
        "Changed weight digest and outputs here"
    }
}

/// Centered-zero bipolar micro-bar for the `"All inclinations"` breakdown grid.
fn paint_inclination_micro_bar(
    ui: &mut Ui,
    value: Option<f64>,
    baseline: Option<f64>,
    p: theme::Palette,
    dark: bool,
) {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(72.0_f32, 14.0_f32), egui::Sense::hover());
    let track = egui::Rect::from_center_size(rect.center(), egui::vec2(72.0_f32, 8.0_f32));
    let painter = ui.painter();
    let cx = track.center().x;
    let cy = track.center().y;
    let half = (track.width() * 0.5_f32 - 3.0_f32).max(1.0_f32);
    let x_for = |v: f64| cx + (v as f32).clamp(-1.0_f32, 1.0_f32) * half;

    painter.rect_filled(track, 4.0_f32, if dark { p.plinth } else { p.field });
    painter.rect_stroke(
        track,
        4.0_f32,
        Stroke::new(0.75_f32, p.border.gamma_multiply(0.85_f32)),
        egui::StrokeKind::Inside,
    );
    painter.vline(
        cx,
        (track.top() - 1.0_f32)..=(track.bottom() + 1.0_f32),
        Stroke::new(1.0_f32, p.muted.gamma_multiply(0.70_f32)),
    );

    if let Some(v) = value {
        let reversed = baseline.is_some_and(|b| b * v < 0.0_f64 && (v - b).abs() >= 1e-4_f64);
        let tone = if reversed {
            p.amber
        } else if v >= 0.0_f64 {
            TEAL
        } else {
            theme::ACCENT
        };
        let bar_ink = p.ink(tone);
        let tip_x = x_for(v);
        if (tip_x - cx).abs() >= 1.0_f32 {
            let fill_rect = egui::Rect::from_min_max(
                egui::pos2(cx.min(tip_x), track.top() + 1.5_f32),
                egui::pos2(cx.max(tip_x), track.bottom() - 1.5_f32),
            );
            painter.rect_filled(fill_rect, 2.0_f32, bar_ink.gamma_multiply(0.82_f32));
        }
        if let Some(b) = baseline {
            let bx = x_for(b);
            if (tip_x - bx).abs() >= 1.5_f32 {
                painter.line_segment(
                    [egui::pos2(bx, cy), egui::pos2(tip_x, cy)],
                    Stroke::new(
                        1.0_f32,
                        if reversed {
                            p.ink(p.amber)
                        } else {
                            p.muted.gamma_multiply(0.70_f32)
                        },
                    ),
                );
            }
            painter.circle_filled(egui::pos2(bx, cy), 2.1_f32, p.panel);
            painter.circle_stroke(
                egui::pos2(bx, cy),
                2.1_f32,
                Stroke::new(0.95_f32, p.muted),
            );
        }
        painter.circle_filled(egui::pos2(tip_x, cy), 2.3_f32, bar_ink);
    }

    let tip = match (baseline, value) {
        (Some(b), Some(v)) => format!("E1 {b:+.4} → {v:+.4} (Δ {:+.4})", v - b),
        (None, Some(v)) => format!("{v:+.4}"),
        _ => "No finite reading".to_owned(),
    };
    resp.on_hover_text(tip);
}

/// Paint the archival collector-plate top ambient wash behind card content,
/// paired with calm Studio specimen chrome.
#[allow(clippy::too_many_arguments)]
fn paint_archival_crest(
    top_painter: &egui::Painter,
    body_painter: &egui::Painter,
    wash_slot: egui::layers::ShapeIdx,
    card_rect: egui::Rect,
    ink: Color32,
    chrome_accent: Option<Color32>,
    p: theme::Palette,
    dark: bool,
) {
    let inner = card_rect.shrink(1.0_f32);
    if inner.width() <= 2.0_f32 || inner.height() <= 2.0_f32 {
        return;
    }

    // 24px top ambient wash mesh following the rounded top corners cleanly
    let wash_h = 24.0_f32.min(inner.height());
    let corner_r = 9.0_f32.min(wash_h).min(inner.width() * 0.5_f32);
    let top_alpha = if dark { 0.085_f32 } else { 0.055_f32 };
    let stops = [
        0.0_f32,
        0.9_f32,
        2.4_f32,
        4.8_f32,
        7.2_f32,
        corner_r,
        wash_h,
    ];
    let mut mesh = egui::Mesh::default();
    let mut prev_y = -1.0_f32;
    let mut rows = 0usize;
    for raw_dy in stops {
        let dy = raw_dy.clamp(0.0_f32, wash_h);
        if dy <= prev_y + 0.01_f32 && rows > 0 {
            continue;
        }
        prev_y = dy;
        let inset = if dy < corner_r {
            let d = corner_r - dy;
            corner_r - (corner_r * corner_r - d * d).max(0.0_f32).sqrt()
        } else {
            0.0_f32
        };
        let t = (dy / wash_h).clamp(0.0_f32, 1.0_f32);
        let color = if t >= 0.999_f32 {
            Color32::TRANSPARENT
        } else {
            ink.gamma_multiply(top_alpha * (1.0_f32 - t))
        };
        let y = inner.top() + dy;
        let x0 = (inner.left() + inset).min(inner.center().x);
        let x1 = (inner.right() - inset).max(inner.center().x);
        mesh.colored_vertex(egui::pos2(x0, y), color);
        mesh.colored_vertex(egui::pos2(x1, y), color);
        if rows > 0 {
            let k = (rows * 2) as u32;
            mesh.add_triangle(k - 2, k - 1, k);
            mesh.add_triangle(k, k - 1, k + 1);
        }
        rows += 1;
    }
    if rows >= 2 {
        body_painter.set(wash_slot, egui::Shape::mesh(mesh));
    }

    design::specimen_card_chrome(top_painter, card_rect, 10.0_f32, chrome_accent, p, dark);
}

/// Painted Epoch Evolution Ring Badge with integrated 1-click epoch switcher popup
/// whenever a persona has more than one adopted epoch.
fn epoch_ring_badge(
    ui: &mut Ui,
    epochs: &[Epoch],
    first: &Epoch,
    active: &Epoch,
    chosen: &Epoch,
    hue: Color32,
    pinned: &mut Option<u64>,
) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let evolved = chosen.epoch > first.epoch;
    let switchable = epochs.len() > 1;
    let badge_hue = if evolved { TEAL } else { hue };

    let label_text = if evolved {
        format!("E{} → E{}", first.epoch, chosen.epoch)
    } else {
        format!("E{} · ORIGIN", chosen.epoch)
    };
    let rt = if evolved {
        design::mono_bold(label_text.as_str(), 11.0_f32)
    } else {
        RichText::new(&label_text).monospace().size(10.5_f32)
    };
    let galley = egui::WidgetText::from(rt).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );

    let pad_x = 8.0_f32;
    let pad_y = 4.0_f32;
    let emblem_w = 18.0_f32;
    let gap = 6.0_f32;
    let chev_w = if switchable { 8.0_f32 } else { 0.0_f32 };
    let total_w = pad_x * 2.0_f32
        + emblem_w
        + gap
        + galley.size().x
        + if switchable { gap + chev_w } else { 0.0_f32 };
    let total_h = galley.size().y.max(emblem_w) + pad_y * 2.0_f32;
    let sense = if switchable {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (_, rect) = ui.allocate_space(egui::vec2(total_w, total_h));
    let resp = ui.interact(rect, ui.id().with("epoch-ring-switch"), sense);
    let active_hi = switchable && (resp.hovered() || resp.has_focus());

    let fill = p.panel.lerp_to_gamma(
        badge_hue,
        if active_hi {
            if dark { 0.16_f32 } else { 0.11_f32 }
        } else if evolved {
            if dark { 0.12_f32 } else { 0.075_f32 }
        } else if dark {
            0.09_f32
        } else {
            0.055_f32
        },
    );
    let badge_ink = p.ink_on(badge_hue, fill);
    let origin_ink = p.ink_on(hue, fill);
    let stroke = if active_hi {
        Stroke::new(1.3_f32, badge_ink)
    } else {
        Stroke::new(
            if evolved { 1.0_f32 } else { 0.9_f32 },
            badge_ink.gamma_multiply(if evolved {
                if dark { 0.52_f32 } else { 0.44_f32 }
            } else if dark {
                0.38_f32
            } else {
                0.32_f32
            }),
        )
    };

    let painter = ui.painter();
    painter.rect(rect, 12.0_f32, fill, stroke, egui::StrokeKind::Inside);

    let emblem_rect = egui::Rect::from_center_size(
        egui::pos2(rect.left() + pad_x + emblem_w * 0.5_f32, rect.center().y),
        egui::vec2(emblem_w, emblem_w),
    );
    paint_epoch_ring_emblem(
        painter,
        emblem_rect,
        evolved,
        chosen.epoch,
        active.epoch,
        origin_ink,
        badge_ink,
        p,
    );

    let text_pos = egui::pos2(
        rect.left() + pad_x + emblem_w + gap,
        rect.center().y - galley.size().y * 0.5_f32,
    );
    painter.galley(text_pos, galley, badge_ink);

    if switchable {
        let c = egui::pos2(rect.right() - pad_x - chev_w * 0.5_f32, rect.center().y);
        let chev_stroke = Stroke::new(1.2_f32, badge_ink.gamma_multiply(0.85_f32));
        painter.line_segment(
            [
                egui::pos2(c.x - 3.0_f32, c.y - 1.4_f32),
                egui::pos2(c.x, c.y + 1.8_f32),
            ],
            chev_stroke,
        );
        painter.line_segment(
            [
                egui::pos2(c.x, c.y + 1.8_f32),
                egui::pos2(c.x + 3.0_f32, c.y - 1.4_f32),
            ],
            chev_stroke,
        );
    }

    let hover_text = if switchable {
        format!(
            "Epoch {} · {}{}\nClick to switch between {} adopted epochs",
            chosen.epoch,
            if chosen.epoch == active.epoch {
                "current".to_owned()
            } else {
                title(&chosen.kind)
            },
            if pinned.is_some() { " (pinned)" } else { "" },
            epochs.len()
        )
    } else {
        format!(
            "Epoch {} · origin model (first and current)",
            chosen.epoch
        )
    };

    if switchable {
        let resp = resp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(hover_text);
        resp.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::WidgetType::ComboBox,
                true,
                format!("Epoch selector: {label_text}"),
            )
        });
        let popup_id = ui.id().with("epoch-ring-popup");
        egui::Popup::menu(&resp)
            .id(popup_id)
            .gap(4.0_f32)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClick)
            .show(|ui| {
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Extend);
                ui.selectable_value(
                    pinned,
                    None,
                    format!("Current · epoch {}", active.epoch),
                );
                for e in epochs.iter().rev() {
                    ui.selectable_value(
                        pinned,
                        Some(e.epoch),
                        format!("Epoch {} · {}", e.epoch, title(&e.kind)),
                    );
                }
            });
    } else {
        resp.on_hover_text(hover_text);
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_epoch_ring_emblem(
    painter: &egui::Painter,
    rect: egui::Rect,
    evolved: bool,
    chosen_epoch: u64,
    active_epoch: u64,
    origin_ink: Color32,
    evo_ink: Color32,
    p: theme::Palette,
) {
    let center = rect.center();
    if !evolved {
        // E1 origin: crisp single ring + glowing 2.4px origin dot
        painter.circle_stroke(
            center,
            6.8_f32,
            Stroke::new(1.2_f32, origin_ink.gamma_multiply(0.80_f32)),
        );
        painter.circle_filled(center, 4.2_f32, origin_ink.gamma_multiply(0.20_f32));
        painter.circle_filled(center, 2.4_f32, origin_ink);
    } else {
        // E2+ evolved: dashed inner E1 ring + bold outer evolution arc + orbital milestone pearl
        widgets::paint_dashed_circle(
            painter,
            center,
            4.1_f32,
            Stroke::new(0.95_f32, origin_ink.gamma_multiply(0.62_f32)),
            8,
        );
        painter.circle_filled(center, 1.15_f32, origin_ink.gamma_multiply(0.65_f32));

        let outer_r = 7.3_f32;
        painter.circle_stroke(
            center,
            outer_r,
            Stroke::new(0.75_f32, evo_ink.gamma_multiply(0.22_f32)),
        );
        let frac = ((chosen_epoch.saturating_sub(1) as f32)
            / (active_epoch.max(2) as f32))
            .clamp(0.58_f32, 0.84_f32);
        let start_a = -std::f32::consts::FRAC_PI_2;
        let sweep = frac * std::f32::consts::TAU;
        let steps = 20usize;
        let arc_pts: Vec<egui::Pos2> = (0..=steps)
            .map(|i| {
                let a = start_a + sweep * (i as f32 / steps as f32);
                center + egui::vec2(a.cos() * outer_r, a.sin() * outer_r)
            })
            .collect();
        painter.add(egui::Shape::line(arc_pts, Stroke::new(1.65_f32, evo_ink)));

        // Orbital milestone pearl at the leading tip of the evolution arc
        let tip_a = start_a + sweep;
        let tip = center + egui::vec2(tip_a.cos() * outer_r, tip_a.sin() * outer_r);
        painter.circle_filled(tip, 3.2_f32, evo_ink.gamma_multiply(0.24_f32));
        painter.circle_filled(tip, 2.0_f32, evo_ink);
        painter.circle_filled(tip, 0.85_f32, p.panel);
    }
}

/// 146×132 Dual-Layer E1-Ghost vs Current Astrolabe Radar Medallion.
#[allow(clippy::too_many_arguments)]
fn paint_specimen_radar_emblem(
    ui: &mut Ui,
    contract: &FeatureContract,
    first: &Epoch,
    chosen: &Epoch,
    show_e1: bool,
    ink: Color32,
    focus: &mut usize,
) -> Option<usize> {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let (rect, resp) =
        ui.allocate_exact_size(egui::vec2(146.0_f32, 132.0_f32), egui::Sense::click());
    let painter = ui.painter();
    let center = rect.center();
    let radius = 31.0_f32;
    let n = contract.outputs.len();
    if n == 0 {
        return None;
    }

    let axis_at = |pos: egui::Pos2| -> Option<usize> {
        let delta = pos - center;
        if delta.length() < 6.0_f32 || delta.length() > radius + 20.0_f32 {
            return None;
        }
        let raw = delta.y.atan2(delta.x) + std::f32::consts::FRAC_PI_2;
        let norm = raw.rem_euclid(std::f32::consts::TAU);
        Some(((norm / std::f32::consts::TAU) * n as f32).round() as usize % n)
    };

    let hover_axis = resp.hover_pos().and_then(axis_at);
    if let Some(pos) = resp.interact_pointer_pos().filter(|_| resp.clicked()) {
        if let Some(idx) = axis_at(pos) {
            *focus = idx;
        }
    }

    let dir_for = |i: usize| -> egui::Vec2 { radar_dir(i, n) };
    let point_for = |i: usize, val: f64| -> egui::Pos2 {
        let finite = if val.is_finite() { val } else { 0.0_f64 };
        let norm = ((finite as f32).clamp(-1.0_f32, 1.0_f32) + 1.0_f32) * 0.5_f32;
        let r = radius * (0.14_f32 + 0.86_f32 * norm);
        center + dir_for(i) * r
    };

    // Recessed astrolabe disc + 1.0px bezel
    let bezel_r = radius + 1.5_f32;
    let disc_fill = if dark { p.plinth } else { p.field };
    painter.circle_filled(center, bezel_r, disc_fill);
    let bezel_color = if dark {
        p.border
    } else {
        p.border.lerp_to_gamma(p.muted, 0.58_f32)
    };
    painter.circle_stroke(center, bezel_r, Stroke::new(1.0_f32, bezel_color));
    painter.circle_stroke(
        center,
        radius * 0.14_f32,
        Stroke::new(
            0.6_f32,
            if dark {
                p.border.gamma_multiply(0.45_f32)
            } else {
                p.border.lerp_to_gamma(p.muted, 0.48_f32)
            },
        ),
    );

    // 12 faint radial spokes
    let spoke_stroke = if dark {
        Stroke::new(0.55_f32, p.border.gamma_multiply(0.50_f32))
    } else {
        Stroke::new(0.65_f32, p.muted.gamma_multiply(0.66_f32))
    };
    for i in 0..n {
        let dir = dir_for(i);
        painter.line_segment([center, center + dir * radius], spoke_stroke);
    }

    // Dashed 0.0 equilibrium ring at 0.57 * radius
    let zero_stroke = Stroke::new(
        0.9_f32,
        p.muted.gamma_multiply(if dark { 0.52_f32 } else { 0.68_f32 }),
    );
    widgets::paint_dashed_circle(painter, center, radius * RADAR_ZERO_RATIO, zero_stroke, 24);

    // Strict finite extraction — never substitute synthetic 0.0 for missing/non-finite axes.
    let e1_vals: Vec<Option<f64>> = contract
        .outputs
        .iter()
        .map(|a| first.inclinations.get(&a.id).copied().filter(|v| v.is_finite()))
        .collect();
    let cur_vals: Vec<Option<f64>> = contract
        .outputs
        .iter()
        .map(|a| chosen.inclinations.get(&a.id).copied().filter(|v| v.is_finite()))
        .collect();
    let e1_pts: Vec<Option<egui::Pos2>> = e1_vals
        .iter()
        .enumerate()
        .map(|(i, v)| v.map(|val| point_for(i, val)))
        .collect();
    let cur_pts: Vec<Option<egui::Pos2>> = cur_vals
        .iter()
        .enumerate()
        .map(|(i, v)| v.map(|val| point_for(i, val)))
        .collect();

    // E1 Ghost layer (ONLY when chosen.epoch > first.epoch && first.numerical != chosen.numerical)
    if show_e1 && e1_pts.iter().filter(|p| p.is_some()).count() >= 2 {
        let e1_stroke = Stroke::new(
            1.1_f32,
            ink.gamma_multiply(if dark { 0.50_f32 } else { 0.68_f32 }),
        );
        for i in 0..n {
            let next = (i + 1) % n;
            if let (Some(pa), Some(pb)) = (e1_pts[i], e1_pts[next]) {
                painter.extend(egui::Shape::dashed_line(&[pa, pb], e1_stroke, 3.2_f32, 2.2_f32));
            }
        }
        for pt in e1_pts.iter().flatten() {
            painter.circle_filled(*pt, 1.5_f32, disc_fill);
            painter.circle_stroke(
                *pt,
                1.5_f32,
                Stroke::new(
                    0.95_f32,
                    ink.gamma_multiply(if dark { 0.58_f32 } else { 0.72_f32 }),
                ),
            );
        }
    }

    // Current layer: GPU Mesh wedges strictly over adjacent finite axes + honest dashed bridges across gaps
    let valid_cur_indices: Vec<usize> = cur_pts
        .iter()
        .enumerate()
        .filter_map(|(i, pt)| pt.map(|_| i))
        .collect();
    if valid_cur_indices.len() >= 2 {
        let mut mesh = egui::Mesh::default();
        let center_col = ink.gamma_multiply(0.04_f32);
        let rim_col = ink.gamma_multiply(if dark { 0.24_f32 } else { 0.20_f32 });
        mesh.colored_vertex(center, center_col);
        let mut vmap = vec![0u32; n];
        for &idx in &valid_cur_indices {
            if let Some(pt) = cur_pts[idx] {
                vmap[idx] = mesh.vertices.len() as u32;
                mesh.colored_vertex(pt, rim_col);
            }
        }
        for i in 0..n {
            let next = (i + 1) % n;
            if cur_pts[i].is_some() && cur_pts[next].is_some() {
                mesh.add_triangle(0, vmap[i], vmap[next]);
            }
        }
        if !mesh.indices.is_empty() {
            painter.add(mesh);
        }
        let gap_stroke = Stroke::new(0.9_f32, ink.gamma_multiply(0.32_f32));
        for k in 0..valid_cur_indices.len() {
            let i0 = valid_cur_indices[k];
            let i1 = valid_cur_indices[(k + 1) % valid_cur_indices.len()];
            let (Some(p0), Some(p1)) = (cur_pts[i0], cur_pts[i1]) else {
                continue;
            };
            if (i0 + 1) % n == i1 {
                painter.line_segment([p0, p1], Stroke::new(1.7_f32, ink));
            } else {
                painter.extend(egui::Shape::dashed_line(&[p0, p1], gap_stroke, 2.4_f32, 3.0_f32));
            }
        }
        for pt in cur_pts.iter().flatten() {
            painter.circle_filled(*pt, 3.1_f32, ink.gamma_multiply(0.22_f32));
            painter.circle_filled(*pt, 2.0_f32, ink);
        }
    }

    // Polarity-Reversal Arrows crossing the 0.0 equilibrium ring on sign-reversed axes
    let rev_ink = p.ink(p.amber);
    if show_e1 {
        for i in 0..n {
            if let (Some(v1), Some(vn), Some(from), Some(to)) =
                (e1_vals[i], cur_vals[i], e1_pts[i], cur_pts[i])
            {
                if v1 * vn < 0.0_f64 && (vn - v1).abs() >= 1e-4_f64 {
                    let delta_vec = to - from;
                    let len = delta_vec.length();
                    if len >= 4.5_f32 {
                        let dir = delta_vec / len;
                        let perp = egui::vec2(-dir.y, dir.x);
                        let start = from + dir * 1.8_f32;
                        let tip = to - dir * 2.1_f32;
                        let shaft_stroke = Stroke::new(1.25_f32, rev_ink);
                        painter.line_segment([start, tip], shaft_stroke);
                        let head_len = 4.0_f32.min(len * 0.42_f32);
                        let head_w = 2.2_f32;
                        let wing_l = tip - dir * head_len + perp * head_w;
                        let wing_r = tip - dir * head_len - perp * head_w;
                        painter.line_segment([tip, wing_l], shaft_stroke);
                        painter.line_segment([tip, wing_r], shaft_stroke);
                    }
                    painter.circle_stroke(to, 3.2_f32, Stroke::new(1.0_f32, rev_ink));
                }
            }
        }
    }

    // Hover preview spoke
    if let Some(h_idx) = hover_axis.filter(|&i| i != *focus) {
        let tip = center + dir_for(h_idx) * radius;
        painter.line_segment(
            [center, tip],
            Stroke::new(
                1.0_f32,
                p.muted.gamma_multiply(if dark { 0.55_f32 } else { 0.66_f32 }),
            ),
        );
    }

    // Synchronized *focus spotlight spoke
    let accent_ink = p.ink(theme::ACCENT);
    let focus_idx = (*focus).min(n.saturating_sub(1));
    let focus_dir = dir_for(focus_idx);
    let focus_tip = center + focus_dir * radius;
    painter.line_segment(
        [center, focus_tip],
        Stroke::new(1.4_f32, accent_ink.gamma_multiply(0.76_f32)),
    );
    painter.circle_stroke(focus_tip, 2.5_f32, Stroke::new(1.2_f32, accent_ink));
    if let Some(focus_pt) = cur_pts[focus_idx] {
        painter.circle_stroke(focus_pt, 4.2_f32, Stroke::new(1.4_f32, accent_ink));
    }

    // 4 cardinal micro-ticks: Expl / Coll / Intg / Warm with collision-free safe bounds
    if n >= 4 {
        let cardinals = [0usize, n / 4, n / 2, (3 * n) / 4];
        let safe_bounds = rect.shrink2(egui::vec2(2.0_f32, 1.0_f32));
        let mut prepared = Vec::with_capacity(4);
        let mut layout_items = Vec::with_capacity(4);
        for idx in cardinals {
            if let Some(axis) = contract.outputs.get(idx) {
                let dir = dir_for(idx);
                let pad = if dir.x.abs() > 0.5_f32 {
                    8.0_f32
                } else {
                    6.5_f32
                };
                let is_focused = idx == focus_idx;
                let tick_color = if is_focused {
                    accent_ink
                } else {
                    p.muted.gamma_multiply(0.75_f32)
                };
                painter.line_segment(
                    [center + dir * bezel_r, center + dir * (bezel_r + 2.0_f32)],
                    Stroke::new(0.9_f32, tick_color),
                );
                let label_col = if is_focused { accent_ink } else { p.muted };
                let galley = painter.layout_no_wrap(
                    radar_axis_code(&axis.id).to_owned(),
                    FontId::monospace(9.5_f32),
                    label_col,
                );
                layout_items.push((dir, pad, galley.size()));
                prepared.push((galley, label_col));
            }
        }
        let placed = layout_radar_perimeter_labels(center, bezel_r, safe_bounds, &layout_items);
        for ((galley, label_col), text_rect) in prepared.into_iter().zip(placed) {
            painter.galley(text_rect.min, galley, label_col);
        }
    }

    // Interactive inline spoke hover callout HUD inside medallion bounds
    if let Some(h_idx) = hover_axis {
        if let Some(axis) = contract.outputs.get(h_idx) {
            let short = widgets::short_axis_label(&axis.id);
            let callout_text = match (show_e1, e1_vals[h_idx], cur_vals[h_idx]) {
                (true, Some(v1), Some(vn)) if (vn - v1).abs() >= 0.01_f64 => {
                    format!("{short} {v1:+.1}→{vn:+.1}")
                }
                (_, _, Some(vn)) => format!("{short} {vn:+.2}"),
                (_, _, None) => format!("{short} —"),
            };
            let callout_col = match (show_e1, e1_vals[h_idx], cur_vals[h_idx]) {
                (true, Some(v1), Some(vn)) if v1 * vn < 0.0_f64 && (vn - v1).abs() >= 1e-4_f64 => {
                    rev_ink
                }
                _ => accent_ink,
            };
            let galley = painter.layout_no_wrap(callout_text, FontId::monospace(9.5_f32), callout_col);
            let gsz = galley.size();
            let cw = (gsz.x + 10.0_f32).min(rect.width() - 4.0_f32);
            let ch = (gsz.y + 4.0_f32).max(14.0_f32);
            // Dock at opposite vertical edge from hovered spoke so it never occludes the spoke tip
            let hover_dir = dir_for(h_idx);
            let cy = if hover_dir.y > 0.0_f32 {
                rect.top() + ch * 0.5_f32 + 1.0_f32
            } else {
                rect.bottom() - ch * 0.5_f32 - 1.0_f32
            };
            let crect = egui::Rect::from_center_size(egui::pos2(rect.center().x, cy), egui::vec2(cw, ch));
            painter.rect(
                crect,
                4.0_f32,
                p.panel,
                Stroke::new(1.0_f32, callout_col.gamma_multiply(0.75_f32)),
                egui::StrokeKind::Inside,
            );
            painter.galley(
                egui::pos2(crect.center().x - gsz.x * 0.5_f32, crect.center().y - gsz.y * 0.5_f32),
                galley,
                callout_col,
            );
        }
    }

    // Hover tooltip showing E1 → E{n} values (or single-epoch value when no distinct E1 baseline)
    let inspect_idx = hover_axis.unwrap_or(focus_idx);
    if let Some(axis) = contract.outputs.get(inspect_idx) {
        let v1_opt = e1_vals[inspect_idx];
        let vn_opt = cur_vals[inspect_idx];
        let fmt_v = |opt: Option<f64>| opt.map(|v| format!("{v:+.3}")).unwrap_or_else(|| "—".to_owned());
        let tip_text = if show_e1 {
            match (v1_opt, vn_opt) {
                (Some(v1), Some(vn)) if v1 * vn < 0.0_f64 && (vn - v1).abs() >= 1e-4_f64 => {
                    let delta = vn - v1;
                    format!(
                        "{}\nPolarity reversal · E{}: {v1:+.3} → E{}: {vn:+.3} (Δ {delta:+.3})\nClick spoke to spotlight across portraits",
                        title(&axis.id),
                        first.epoch,
                        chosen.epoch
                    )
                }
                (Some(v1), Some(vn)) => {
                    let delta = vn - v1;
                    format!(
                        "{}\nE{}: {v1:+.3} → E{}: {vn:+.3} (Δ {delta:+.3})\nClick spoke to spotlight across portraits",
                        title(&axis.id),
                        first.epoch,
                        chosen.epoch
                    )
                }
                _ => format!(
                    "{}\nE{}: {} → E{}: {}\nClick spoke to spotlight across portraits",
                    title(&axis.id),
                    first.epoch,
                    fmt_v(v1_opt),
                    chosen.epoch,
                    fmt_v(vn_opt)
                ),
            }
        } else if chosen.epoch > first.epoch {
            format!(
                "{}\nE{}: {} (same package as E{})\nClick spoke to spotlight across portraits",
                title(&axis.id),
                chosen.epoch,
                fmt_v(vn_opt),
                first.epoch
            )
        } else {
            format!(
                "{}\nE{}: {}\nClick spoke to spotlight across portraits",
                title(&axis.id),
                chosen.epoch,
                fmt_v(vn_opt)
            )
        };
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(tip_text);
    }
    hover_axis
}

fn arch_pill(ui: &mut Ui, text: &str, color: Color32, strong: bool, hover: String) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let base_surface = if dark { p.field } else { p.panel };
    let fill = base_surface.lerp_to_gamma(
        color,
        if strong {
            if dark { 0.16_f32 } else { 0.10_f32 }
        } else if dark {
            0.10_f32
        } else {
            0.06_f32
        },
    );
    let ink = p.ink_on(color, fill);
    let rt = if strong {
        design::mono_bold(text, 10.5_f32)
    } else {
        RichText::new(text).monospace().size(10.5_f32)
    };
    let galley = egui::WidgetText::from(rt).into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        f32::INFINITY,
        egui::FontSelection::Default,
    );
    let pad_x = 5.5_f32;
    let pad_y = 2.0_f32;
    let size = egui::vec2(galley.size().x + pad_x * 2.0_f32, galley.size().y + pad_y * 2.0_f32);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::hover());
    let stroke = Stroke::new(
        if strong { 0.95_f32 } else { 0.75_f32 },
        ink.gamma_multiply(if strong { 0.52_f32 } else { 0.32_f32 }),
    );
    let painter = ui.painter();
    painter.rect(rect, 5.0_f32, fill, stroke, egui::StrokeKind::Inside);
    painter.galley(
        egui::pos2(rect.left() + pad_x, rect.center().y - galley.size().y * 0.5_f32),
        galley,
        ink,
    );
    resp.on_hover_text(hover);
}

/// Unified Recessed Neural Anatomy Strip with framed `arch_pill` badges
/// (`E1`, `H0`, `33 params`, optional `● VAD`).
fn neural_anatomy_strip(ui: &mut Ui, epoch: u64, arch: &ArchSummary, hue: Color32) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    egui::Frame::new()
        .fill(p.field)
        .stroke(Stroke::new(
            0.75_f32,
            p.border.gamma_multiply(if dark { 0.72_f32 } else { 0.85_f32 }),
        ))
        .corner_radius(6)
        .inner_margin(egui::Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.set_min_width((ui.available_width() - 2.0_f32).max(0.0_f32));
            ui.set_min_height(18.0_f32);
            ui.spacing_mut().interact_size.y = 18.0_f32;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
                arch_pill(
                    ui,
                    &format!("E{epoch}"),
                    hue,
                    true,
                    format!("Epoch {epoch} adopted character model"),
                );

                let hidden_hover = if arch.hidden_units == 0 {
                    "0 hidden units · direct linear + bias network".to_owned()
                } else {
                    format!(
                        "{} (ReLU nonlinear interaction layer)",
                        counted(arch.hidden_units as u64, "hidden unit", "hidden units")
                    )
                };
                arch_pill(
                    ui,
                    &format!("H{}", arch.hidden_units),
                    PURPLE,
                    arch.hidden_units > 0,
                    hidden_hover,
                );

                let params_label = counted(arch.params as u64, "param", "params");
                let params_hover = format!(
                    "{}\nBias: {} · Direct: {} · Hidden/Output: {}",
                    counted(
                        arch.params as u64,
                        "nonzero parameter",
                        "nonzero parameters"
                    ),
                    arch.bias_params,
                    arch.direct_params,
                    arch.hidden_params
                );
                arch_pill(ui, &params_label, theme::BLUE, false, params_hover);

                // Vivid VAD badge ONLY lit when real affective VAD coupling exists
                if !arch.vad_axes.is_empty() {
                    let names_lower = arch.vad_axes.join(", ");
                    let verb = if arch.vad_axes.len() == 1 {
                        "affects"
                    } else {
                        "affect"
                    };
                    let target = if arch.vad_outputs > 0 {
                        counted(arch.vad_outputs as u64, "output axis", "output axes")
                    } else {
                        "outputs".to_owned()
                    };
                    let vad_hover = format!(
                        "VAD wired: {names_lower} {verb} {target}\nVAD = Valence (pleasantness), Arousal (activation), Dominance (control)"
                    );
                    arch_pill(ui, "● VAD", VAD_ROSE, true, vad_hover);
                }
            });
        });
}

#[derive(Clone, Copy)]
struct AxisShift<'a> {
    idx: usize,
    id: &'a str,
    meaning: &'a str,
    v1: f64,
    vn: f64,
    delta: f64,
    reversed: bool,
}

/// Highlight the top shifted inclination axes and polarity reversals between Epoch 1 and an evolved epoch.
fn evolution_delta_strip(
    ui: &mut Ui,
    contract: &FeatureContract,
    first: &Epoch,
    chosen: &Epoch,
    side_by_side: bool,
    focus: &mut usize,
) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let mut all_shifts: Vec<AxisShift<'_>> = contract
        .outputs
        .iter()
        .enumerate()
        .filter_map(|(idx, axis)| {
            let v1 = first.inclinations.get(&axis.id).copied()?;
            let vn = chosen.inclinations.get(&axis.id).copied()?;
            let delta = vn - v1;
            (v1.is_finite() && vn.is_finite() && delta.is_finite() && delta.abs() >= 1e-4_f64)
                .then_some(AxisShift {
                    idx,
                    id: axis.id.as_str(),
                    meaning: axis.meaning.as_str(),
                    v1,
                    vn,
                    delta,
                    reversed: v1 * vn < 0.0_f64,
                })
        })
        .collect();
    all_shifts.sort_by(|a, b| {
        b.reversed
            .cmp(&a.reversed)
            .then_with(|| b.delta.abs().total_cmp(&a.delta.abs()))
    });
    let total_reversals = all_shifts.iter().filter(|s| s.reversed).count();
    let max_pills = if total_reversals > 0 { 4 } else { 3 };
    let shifts: Vec<AxisShift<'_>> = all_shifts.iter().take(max_pills).copied().collect();

    let strip_fill = p.panel;
    let strip_teal_ink = p.ink_on(TEAL, strip_fill);
    let strip_muted = p.ink_on(p.muted, strip_fill);
    ui.vertical(|ui| {
        let strip_w = ui.available_width().max(120.0_f32);
        ui.set_min_width(strip_w);
        if side_by_side {
            ui.set_min_height(108.0_f32);
        }
        ui.spacing_mut().interact_size.y = 18.0_f32;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 3.0_f32);
            ui.add(
                egui::Label::new(
                    design::mono_bold(format!("E{} → E{}", first.epoch, chosen.epoch), 10.5_f32)
                        .color(strip_teal_ink),
                )
                .wrap_mode(egui::TextWrapMode::Extend)
                .selectable(false),
            );
            ui.add(
                egui::Label::new(
                    RichText::new("EVOLUTION DELTA")
                        .monospace()
                        .size(10.0_f32)
                        .color(strip_muted)
                        .extra_letter_spacing(0.8_f32),
                )
                .wrap_mode(egui::TextWrapMode::Extend)
                .selectable(false),
            );
            if total_reversals > 0 {
                arch_pill(
                    ui,
                    &format!(
                        "↔ {}",
                        counted(total_reversals as u64, "reversal", "reversals")
                    ),
                    p.amber,
                    true,
                    format!(
                        "{} reversed sign between E{} and E{} (E{} × E{} < 0)",
                        counted(
                            total_reversals as u64,
                            "inclination axis",
                            "inclination axes"
                        ),
                        first.epoch,
                        chosen.epoch,
                        first.epoch,
                        chosen.epoch
                    ),
                );
            }
        });
        ui.add_space(3.0_f32);
        design::divider_h(ui);
        if shifts.is_empty() {
            ui.add_space(6.0_f32);
            ui.small(
                RichText::new(if first.package == chosen.package {
                    "Rolled back to the first package · Δ 0.00"
                } else if first.numerical == chosen.numerical {
                    "Same numerical parameters as E1 · Δ 0.00"
                } else {
                    "No output shift on this situation · Δ 0.00"
                })
                .color(strip_muted),
            );
            return;
        }
        ui.add_space(6.0_f32);
        let max_pill_w = strip_w.max(120.0_f32);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 5.0_f32);
            for shift in &shifts {
                let selected = *focus == shift.idx;
                let badge_hue = if shift.reversed {
                    p.amber
                } else if shift.delta >= 0.0_f64 {
                    TEAL
                } else {
                    theme::ACCENT
                };

                let val_text = if shift.reversed {
                    format!("{:+.2} → {:+.2} ↔", shift.v1, shift.vn)
                } else {
                    let arrow = if shift.delta >= 0.0_f64 { "↑" } else { "↓" };
                    format!("{arrow}{:+.2}", shift.delta)
                };
                let val_galley = egui::WidgetText::from(design::mono_bold(
                    val_text.as_str(),
                    10.5_f32,
                ))
                .into_galley(
                    ui,
                    Some(egui::TextWrapMode::Extend),
                    f32::INFINITY,
                    egui::FontSelection::Default,
                );

                let pad_x = 7.0_f32;
                let pad_y = 3.5_f32;
                let gap = 5.0_f32;
                let arc_w = if shift.reversed { 18.0_f32 } else { 0.0_f32 };
                let arc_extra = if shift.reversed { arc_w + gap } else { 0.0_f32 };
                let max_name_w = (max_pill_w
                    - pad_x * 2.0_f32
                    - arc_extra
                    - gap
                    - val_galley.size().x)
                    .max(36.0_f32);
                let name_text = title(shift.id);
                let mut name_galley = egui::WidgetText::from(design::semibold(
                    name_text.as_str(),
                    12.0_f32,
                ))
                .into_galley(
                    ui,
                    Some(egui::TextWrapMode::Extend),
                    f32::INFINITY,
                    egui::FontSelection::Default,
                );
                if name_galley.size().x > max_name_w {
                    name_galley = egui::WidgetText::from(design::semibold(
                        name_text.as_str(),
                        12.0_f32,
                    ))
                    .into_galley(
                        ui,
                        Some(egui::TextWrapMode::Truncate),
                        max_name_w,
                        egui::FontSelection::Default,
                    );
                }

                let name_size = name_galley.size();
                let val_size = val_galley.size();
                let pill_w = (pad_x * 2.0_f32
                    + arc_extra
                    + name_size.x
                    + gap
                    + val_size.x)
                    .min(max_pill_w);
                let content_h = name_size.y.max(val_size.y).max(12.0_f32);
                let pill_h = content_h + pad_y * 2.0_f32;

                let (_, rect) = ui.allocate_space(egui::vec2(pill_w, pill_h));
                let resp = ui.interact(
                    rect,
                    ui.id().with(("evo-delta", shift.idx)),
                    egui::Sense::click(),
                );
                let hovered = resp.hovered() || resp.has_focus();
                let chip_fill = if selected {
                    p.panel.lerp_to_gamma(
                        badge_hue,
                        if dark { 0.16_f32 } else { 0.11_f32 },
                    )
                } else if hovered {
                    p.panel.lerp_to_gamma(
                        badge_hue,
                        if dark { 0.13_f32 } else { 0.085_f32 },
                    )
                } else {
                    p.panel.lerp_to_gamma(
                        badge_hue,
                        if shift.reversed {
                            if dark { 0.11_f32 } else { 0.07_f32 }
                        } else if dark {
                            0.085_f32
                        } else {
                            0.05_f32
                        },
                    )
                };
                let badge_ink = p.ink_on(badge_hue, chip_fill);
                let name_color = if selected {
                    badge_ink
                } else {
                    p.ink_on(p.text, chip_fill)
                };
                let chip_stroke = if selected {
                    Stroke::new(1.4_f32, badge_ink)
                } else if hovered {
                    Stroke::new(1.15_f32, badge_ink.gamma_multiply(0.85_f32))
                } else if shift.reversed {
                    Stroke::new(1.1_f32, badge_ink.gamma_multiply(0.60_f32))
                } else {
                    Stroke::new(0.85_f32, badge_ink.gamma_multiply(0.38_f32))
                };

                let painter = ui.painter();
                painter.rect(rect, 6.0_f32, chip_fill, chip_stroke, egui::StrokeKind::Inside);

                let mut cursor_x = rect.left() + pad_x;
                let cy = rect.center().y;
                if shift.reversed {
                    let arc_rect = egui::Rect::from_center_size(
                        egui::pos2(cursor_x + arc_w * 0.5_f32, cy),
                        egui::vec2(arc_w, 12.0_f32),
                    );
                    paint_reversal_arc_glyph(
                        painter,
                        arc_rect,
                        shift.v1 < 0.0_f64,
                        badge_ink,
                        chip_fill,
                        p,
                    );
                    cursor_x += arc_w + gap;
                }
                painter.galley(
                    egui::pos2(cursor_x, cy - name_size.y * 0.5_f32),
                    name_galley,
                    name_color,
                );
                cursor_x += name_size.x + gap;
                painter.galley(
                    egui::pos2(cursor_x, cy - val_size.y * 0.5_f32),
                    val_galley,
                    badge_ink,
                );

                let hover_text = if shift.reversed {
                    format!(
                        "{}\nPolarity reversal · E{}: {:+.3} → E{}: {:+.3} (Δ {:+.3})\nClick to spotlight across all portraits",
                        shift.meaning, first.epoch, shift.v1, chosen.epoch, shift.vn, shift.delta
                    )
                } else {
                    format!(
                        "{}\nE{}: {:+.3} → E{}: {:+.3} (Δ {:+.3})\nClick to spotlight across all portraits",
                        shift.meaning, first.epoch, shift.v1, chosen.epoch, shift.vn, shift.delta
                    )
                };
                let resp = resp
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(hover_text);
                resp.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::SelectableLabel,
                        true,
                        selected,
                        name_text.as_str(),
                    )
                });
                if resp.clicked() {
                    *focus = shift.idx;
                }
            }
        });
    });
}

/// Custom painted 18×12 zero-crossing curved arc glyph for polarity-reversal pills:
/// vertical `0` equilibrium tick + quadratic arc + crisp arrowhead in `rev_ink`.
fn paint_reversal_arc_glyph(
    painter: &egui::Painter,
    rect: egui::Rect,
    neg_to_pos: bool,
    rev_ink: Color32,
    origin_fill: Color32,
    p: theme::Palette,
) {
    let cx = rect.center().x;
    painter.line_segment(
        [
            egui::pos2(cx, rect.top() + 0.8_f32),
            egui::pos2(cx, rect.bottom() - 0.8_f32),
        ],
        Stroke::new(
            0.9_f32,
            p.muted.gamma_multiply(if p.dark { 0.62_f32 } else { 0.66_f32 }),
        ),
    );
    let (start, ctrl, end) = if neg_to_pos {
        (
            egui::pos2(rect.left() + 2.2_f32, rect.bottom() - 2.4_f32),
            egui::pos2(cx, rect.top() - 0.6_f32),
            egui::pos2(rect.right() - 2.0_f32, rect.top() + 3.0_f32),
        )
    } else {
        (
            egui::pos2(rect.right() - 2.2_f32, rect.top() + 2.8_f32),
            egui::pos2(cx, rect.bottom() + 0.6_f32),
            egui::pos2(rect.left() + 2.0_f32, rect.bottom() - 2.6_f32),
        )
    };
    let stroke = Stroke::new(1.3_f32, rev_ink);
    painter.circle_filled(start, 1.5_f32, origin_fill);
    painter.circle_stroke(start, 1.5_f32, Stroke::new(1.0_f32, rev_ink));
    painter.add(egui::epaint::QuadraticBezierShape::from_points_stroke(
        [start, ctrl, end],
        false,
        Color32::TRANSPARENT,
        stroke,
    ));
    let tangent = (end - ctrl).normalized();
    let perp = egui::vec2(-tangent.y, tangent.x);
    let head_len = 3.5_f32;
    let head_w = 1.9_f32;
    painter.line_segment(
        [end, end - tangent * head_len + perp * head_w],
        Stroke::new(1.25_f32, rev_ink),
    );
    painter.line_segment(
        [end, end - tangent * head_len - perp * head_w],
        Stroke::new(1.25_f32, rev_ink),
    );
}

#[derive(Clone, Copy)]
struct OriginPole<'a> {
    idx: usize,
    id: &'a str,
    meaning: &'a str,
    value: f64,
    dominant: bool,
}

/// Visual parity helper for E1 origin portraits:
/// shows top 2 dominant (`> 0`) and top 2 restrained (`< 0`) clickable spotlight pills
/// strictly from real recorded inclinations (zero fabricated data).
fn origin_poles_strip(
    ui: &mut Ui,
    contract: &FeatureContract,
    chosen: &Epoch,
    side_by_side: bool,
    focus: &mut usize,
) {
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;

    let mut dominant: Vec<OriginPole<'_>> = contract
        .outputs
        .iter()
        .enumerate()
        .filter_map(|(idx, axis)| {
            let value = chosen.inclinations.get(&axis.id).copied()?;
            (value.is_finite() && value > 1e-4_f64).then_some(OriginPole {
                idx,
                id: axis.id.as_str(),
                meaning: axis.meaning.as_str(),
                value,
                dominant: true,
            })
        })
        .collect();
    dominant.sort_by(|a, b| b.value.total_cmp(&a.value));
    dominant.truncate(2);

    let mut restrained: Vec<OriginPole<'_>> = contract
        .outputs
        .iter()
        .enumerate()
        .filter_map(|(idx, axis)| {
            let value = chosen.inclinations.get(&axis.id).copied()?;
            (value.is_finite() && value < -1e-4_f64).then_some(OriginPole {
                idx,
                id: axis.id.as_str(),
                meaning: axis.meaning.as_str(),
                value,
                dominant: false,
            })
        })
        .collect();
    restrained.sort_by(|a, b| a.value.total_cmp(&b.value));
    restrained.truncate(2);

    let mut poles = Vec::with_capacity(dominant.len() + restrained.len());
    poles.extend(dominant);
    poles.extend(restrained);

    let strip_muted = p.ink_on(p.muted, p.panel);
    ui.vertical(|ui| {
        let strip_w = ui.available_width().max(120.0_f32);
        ui.set_min_width(strip_w);
        if side_by_side {
            ui.set_min_height(108.0_f32);
        }
        ui.spacing_mut().interact_size.y = 18.0_f32;
        ui.label(
            RichText::new("ORIGIN TEMPERAMENT · SIGNATURE POLES")
                .monospace()
                .size(10.0_f32)
                .color(strip_muted)
                .extra_letter_spacing(0.8_f32),
        );
        ui.add_space(3.0_f32);
        design::divider_h(ui);
        if poles.is_empty() {
            ui.add_space(6.0_f32);
            ui.small(
                RichText::new("Neutral origin inclinations · 0.00 across axes")
                    .color(strip_muted),
            );
            return;
        }
        ui.add_space(6.0_f32);
        let max_pill_w = strip_w.max(120.0_f32);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0_f32, 5.0_f32);
            for pole in &poles {
                let selected = *focus == pole.idx;
                let badge_hue = if pole.dominant { TEAL } else { theme::ACCENT };

                let arrow = if pole.dominant { "↑" } else { "↓" };
                let val_text = format!("{arrow}{:+.2}", pole.value);
                let val_galley = egui::WidgetText::from(design::mono_bold(
                    val_text.as_str(),
                    10.5_f32,
                ))
                .into_galley(
                    ui,
                    Some(egui::TextWrapMode::Extend),
                    f32::INFINITY,
                    egui::FontSelection::Default,
                );

                let pad_x = 7.0_f32;
                let pad_y = 3.5_f32;
                let gap = 5.0_f32;
                let max_name_w = (max_pill_w - pad_x * 2.0_f32 - gap - val_galley.size().x)
                    .max(36.0_f32);
                let name_text = title(pole.id);
                let mut name_galley = egui::WidgetText::from(design::semibold(
                    name_text.as_str(),
                    12.0_f32,
                ))
                .into_galley(
                    ui,
                    Some(egui::TextWrapMode::Extend),
                    f32::INFINITY,
                    egui::FontSelection::Default,
                );
                if name_galley.size().x > max_name_w {
                    name_galley = egui::WidgetText::from(design::semibold(
                        name_text.as_str(),
                        12.0_f32,
                    ))
                    .into_galley(
                        ui,
                        Some(egui::TextWrapMode::Truncate),
                        max_name_w,
                        egui::FontSelection::Default,
                    );
                }

                let name_size = name_galley.size();
                let val_size = val_galley.size();
                let pill_w = (pad_x * 2.0_f32 + name_size.x + gap + val_size.x).min(max_pill_w);
                let content_h = name_size.y.max(val_size.y).max(10.0_f32);
                let pill_h = content_h + pad_y * 2.0_f32;

                let (_, rect) = ui.allocate_space(egui::vec2(pill_w, pill_h));
                let resp = ui.interact(
                    rect,
                    ui.id().with(("origin-pole", pole.idx)),
                    egui::Sense::click(),
                );
                let hovered = resp.hovered() || resp.has_focus();
                let chip_fill = if selected {
                    p.panel
                        .lerp_to_gamma(badge_hue, if dark { 0.16_f32 } else { 0.11_f32 })
                } else if hovered {
                    p.panel
                        .lerp_to_gamma(badge_hue, if dark { 0.13_f32 } else { 0.085_f32 })
                } else {
                    p.panel
                        .lerp_to_gamma(badge_hue, if dark { 0.085_f32 } else { 0.05_f32 })
                };
                let badge_ink = p.ink_on(badge_hue, chip_fill);
                let name_color = if selected {
                    badge_ink
                } else {
                    p.ink_on(p.text, chip_fill)
                };
                let chip_stroke = if selected {
                    Stroke::new(1.4_f32, badge_ink)
                } else if hovered {
                    Stroke::new(1.15_f32, badge_ink.gamma_multiply(0.85_f32))
                } else {
                    Stroke::new(0.85_f32, badge_ink.gamma_multiply(0.38_f32))
                };

                let painter = ui.painter();
                painter.rect(rect, 6.0_f32, chip_fill, chip_stroke, egui::StrokeKind::Inside);

                let mut cursor_x = rect.left() + pad_x;
                let cy = rect.center().y;
                painter.galley(
                    egui::pos2(cursor_x, cy - name_size.y * 0.5_f32),
                    name_galley,
                    name_color,
                );
                cursor_x += name_size.x + gap;
                painter.galley(
                    egui::pos2(cursor_x, cy - val_size.y * 0.5_f32),
                    val_galley,
                    badge_ink,
                );

                let kind = if pole.dominant {
                    "Dominant origin pole"
                } else {
                    "Restrained origin pole"
                };
                let resp = resp
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(format!(
                        "{}\n{kind} · E{}: {:+.3}\nClick to spotlight across all portraits",
                        pole.meaning, chosen.epoch, pole.value
                    ));
                resp.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::SelectableLabel,
                        true,
                        selected,
                        name_text.as_str(),
                    )
                });
                if resp.clicked() {
                    *focus = pole.idx;
                }
            }
        });
    });
}

pub(super) fn ribbon_axis_abbr(id: &str) -> &str {
    match id {
        "exploration" => "Ex",
        "verification" => "Vf",
        "clarification" => "Cl",
        "collaboration" => "Co",
        "challenge" => "Ch",
        "revision" => "Rv",
        "integration" => "In",
        "persistence" => "Ps",
        "initiative" => "It",
        "warmth" => "Wm",
        "assertiveness" => "As",
        "detail" => "Dt",
        other => other.get(..2).unwrap_or(other),
    }
}

/// Calibrated 50px 12-axis discrete inclination stem-and-dot ribbon in contract order
/// with 2-letter column ticks, auto-contrast zero band, and instant live hover reporting.
/// Missing/non-finite axes stay blank gaps. Returns the currently hovered axis index.
#[allow(clippy::too_many_arguments)]
fn chart(
    ui: &mut Ui,
    contract: &FeatureContract,
    first: &Epoch,
    chosen: &Epoch,
    show_e1_baseline: bool,
    ink: Color32,
    focus: &mut usize,
) -> Option<usize> {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), 50.0_f32),
        egui::Sense::click(),
    );
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 6.0_f32, p.field);
    painter.rect_stroke(
        rect,
        6.0_f32,
        Stroke::new(
            0.75_f32,
            if dark {
                p.border.gamma_multiply(0.60_f32)
            } else {
                p.border.lerp_to_gamma(p.muted, 0.55_f32)
            },
        ),
        egui::StrokeKind::Inside,
    );

    let count = contract.outputs.len();
    if count == 0 {
        return None;
    }

    let label_right = rect.left() + 21.0_f32;
    let plot_left = rect.left() + 30.0_f32;
    let right = (rect.right() - 10.0_f32).max(plot_left + 1.0_f32);
    let top = rect.top() + 6.0_f32;
    let bottom = rect.bottom() - 16.0_f32;
    let tick_y = rect.bottom() - 7.5_f32;
    let denom = count.saturating_sub(1).max(1) as f32;
    let x = |i: usize| egui::lerp(plot_left..=right, i as f32 / denom);
    let y = |v: f64| {
        let clamped = (v as f32).clamp(-1.0_f32, 1.0_f32);
        egui::lerp(bottom..=top, (clamped + 1.0_f32) * 0.5_f32)
    };
    let y_zero = y(0.0_f64);
    let zero_ink = p.ink_on(p.muted, p.field);

    let nearest = |pos: egui::Pos2| {
        (((pos.x - plot_left) / (right - plot_left)).clamp(0.0_f32, 1.0_f32) * denom).round()
            as usize
    };
    if let Some(pos) = response
        .interact_pointer_pos()
        .filter(|_| response.clicked())
    {
        *focus = nearest(pos).min(count - 1);
    }
    let hover_idx = response.hover_pos().map(|pos| nearest(pos).min(count - 1));

    // Auto-contrast equilibrium zero band so neutral readings separate cleanly in light & dark modes
    let zero_band = egui::Rect::from_min_max(
        egui::pos2(plot_left - 2.0_f32, y_zero - 2.5_f32),
        egui::pos2(right + 2.0_f32, y_zero + 2.5_f32),
    );
    painter.rect_filled(
        zero_band,
        1.5_f32,
        zero_ink.gamma_multiply(if dark { 0.14_f32 } else { 0.09_f32 }),
    );

    // Guide lines: faint solid −1 / +1 rails and crisp auto-contrast dashed 0.0 equilibrium meridian
    for (value, sign) in [(-1.0_f64, "−1"), (0.0_f64, "0"), (1.0_f64, "+1")] {
        let gy = y(value);
        painter.text(
            egui::pos2(label_right, gy),
            egui::Align2::RIGHT_CENTER,
            sign,
            FontId::monospace(8.5_f32),
            zero_ink,
        );
        if value == 0.0_f64 {
            painter.extend(egui::Shape::dashed_line(
                &[
                    egui::pos2(plot_left - 2.0_f32, gy),
                    egui::pos2(right + 2.0_f32, gy),
                ],
                Stroke::new(
                    1.0_f32,
                    zero_ink.gamma_multiply(if dark { 0.62_f32 } else { 0.72_f32 }),
                ),
                3.5_f32,
                3.0_f32,
            ));
        } else {
            painter.line_segment(
                [
                    egui::pos2(plot_left - 2.0_f32, gy),
                    egui::pos2(right + 2.0_f32, gy),
                ],
                Stroke::new(
                    0.75_f32,
                    if dark {
                        p.hairline
                    } else {
                        p.border.lerp_to_gamma(p.muted, 0.48_f32)
                    },
                ),
            );
        }
    }

    // Strict finite extraction — no synthetic 0.0 substitution for missing axes.
    let v_first_series: Vec<Option<f64>> = contract
        .outputs
        .iter()
        .map(|a| first.inclinations.get(&a.id).copied().filter(|v| v.is_finite()))
        .collect();
    let v_chosen_series: Vec<Option<f64>> = contract
        .outputs
        .iter()
        .map(|a| chosen.inclinations.get(&a.id).copied().filter(|v| v.is_finite()))
        .collect();

    // Tactile hover preview crosshair + focused axis vertical spotlight cursor
    let focus_idx = (*focus).min(count - 1);
    if let Some(h_idx) = hover_idx.filter(|&i| i != focus_idx) {
        painter.line_segment(
            [
                egui::pos2(x(h_idx), rect.top() + 3.0_f32),
                egui::pos2(x(h_idx), bottom + 2.0_f32),
            ],
            Stroke::new(0.95_f32, zero_ink.gamma_multiply(0.55_f32)),
        );
    }
    let accent_ink = p.ink(theme::ACCENT);
    let rev_ink = p.ink(p.amber);
    let text_on_field = p.ink_on(p.text, p.field);
    painter.line_segment(
        [
            egui::pos2(x(focus_idx), rect.top() + 2.5_f32),
            egui::pos2(x(focus_idx), bottom + 2.0_f32),
        ],
        Stroke::new(1.2_f32, accent_ink.gamma_multiply(0.65_f32)),
    );

    // 12 discrete calibrated stem-and-dot specimen marks + 2-letter column ticks
    for i in 0..count {
        let xi = x(i);
        let is_focus = i == focus_idx;
        let is_hover = hover_idx == Some(i);
        // Baseline meridian tick for every discrete trait column
        painter.line_segment(
            [egui::pos2(xi, y_zero - 2.0_f32), egui::pos2(xi, y_zero + 2.0_f32)],
            Stroke::new(
                0.8_f32,
                if dark {
                    p.border.gamma_multiply(0.75_f32)
                } else {
                    p.border.lerp_to_gamma(p.muted, 0.55_f32)
                },
            ),
        );

        let v1_opt = if show_e1_baseline {
            v_first_series[i]
        } else {
            None
        };
        let vn_opt = v_chosen_series[i];
        let reversed = match (v1_opt, vn_opt) {
            (Some(v1), Some(vn)) => v1 * vn < 0.0_f64 && (vn - v1).abs() >= 1e-4_f64,
            _ => false,
        };
        let shifted = match (v1_opt, vn_opt) {
            (Some(v1), Some(vn)) => (vn - v1).abs() >= 1e-4_f64,
            _ => false,
        };

        // 1. Discrete value stem from 0.0 meridian to chosen value
        if let Some(vn) = vn_opt {
            let yn = y(vn);
            let p_zero = egui::pos2(xi, y_zero);
            let p_n = egui::pos2(xi, yn);
            if (yn - y_zero).abs() >= 1.2_f32 {
                if is_focus || is_hover || vn.abs() >= 0.55_f64 {
                    painter.line_segment(
                        [p_zero, p_n],
                        Stroke::new(
                            4.0_f32,
                            ink.gamma_multiply(if dark { 0.16_f32 } else { 0.11_f32 }),
                        ),
                    );
                }
                let stem_w = if is_focus || is_hover { 2.2_f32 } else { 1.75_f32 };
                let stem_alpha = if is_focus || is_hover {
                    0.92_f32
                } else if dark {
                    0.68_f32
                } else {
                    0.72_f32
                };
                painter.line_segment(
                    [p_zero, p_n],
                    Stroke::new(stem_w, ink.gamma_multiply(stem_alpha)),
                );
            }
        }

        // 2. E1 -> En evolution bridge stem (gold across 0.0 when polarity reversed!)
        if shifted {
            if let (Some(v1), Some(vn)) = (v1_opt, vn_opt) {
                let p1 = egui::pos2(xi, y(v1));
                let pn = egui::pos2(xi, y(vn));
                if reversed {
                    painter.line_segment([p1, pn], Stroke::new(1.7_f32, rev_ink));
                    let dr = 2.2_f32;
                    painter.add(egui::Shape::convex_polygon(
                        vec![
                            egui::pos2(xi, y_zero - dr),
                            egui::pos2(xi + dr, y_zero),
                            egui::pos2(xi, y_zero + dr),
                            egui::pos2(xi - dr, y_zero),
                        ],
                        rev_ink,
                        Stroke::NONE,
                    ));
                } else {
                    painter.line_segment(
                        [p1, pn],
                        Stroke::new(1.2_f32, ink.gamma_multiply(0.75_f32)),
                    );
                }
            }
        }

        // 3. Hollow E1 origin mark (ONLY when distinct E1 baseline exists & axis is finite)
        if let Some(v1) = v1_opt {
            let p1 = egui::pos2(xi, y(v1));
            painter.circle_filled(p1, 2.2_f32, p.field);
            painter.circle_stroke(
                p1,
                2.6_f32,
                Stroke::new(0.95_f32, p.muted.gamma_multiply(0.88_f32)),
            );
        }

        // 4. Crisp solid chosen-epoch specimen dot (omitted if axis has no finite reading)
        if let Some(vn) = vn_opt {
            let pn = egui::pos2(xi, y(vn));
            if is_focus {
                painter.circle_stroke(
                    pn,
                    4.8_f32,
                    Stroke::new(1.15_f32, accent_ink.gamma_multiply(0.80_f32)),
                );
                painter.circle_filled(pn, 3.2_f32, p.field);
                painter.circle_filled(pn, 2.8_f32, ink);
            } else if reversed {
                painter.circle_filled(pn, 3.2_f32, p.field);
                painter.circle_stroke(pn, 3.0_f32, Stroke::new(1.05_f32, rev_ink));
                painter.circle_filled(pn, 2.1_f32, ink);
            } else {
                let r = if is_hover { 2.8_f32 } else { 2.3_f32 };
                painter.circle_filled(pn, r + 0.7_f32, p.field);
                painter.circle_filled(pn, r, ink);
            }
        }

        // 5. Crisp 2-letter axis tick along the bottom so no column is ever unlabeled
        let tick_col = if is_hover {
            text_on_field
        } else if is_focus {
            accent_ink
        } else if reversed {
            rev_ink
        } else {
            zero_ink
        };
        painter.text(
            egui::pos2(xi, tick_y),
            egui::Align2::CENTER_CENTER,
            ribbon_axis_abbr(&contract.outputs[i].id),
            FontId::monospace(if is_focus || is_hover { 8.8_f32 } else { 8.3_f32 }),
            tick_col,
        );
    }

    if let Some(idx) = hover_idx {
        let axis_def = &contract.outputs[idx];
        let axis = &axis_def.id;
        let abbr = ribbon_axis_abbr(axis);
        let v_first = v_first_series[idx];
        let v_chosen = v_chosen_series[idx];
        let legend = contract
            .outputs
            .iter()
            .map(|a| format!("{}={}", ribbon_axis_abbr(&a.id), title(&a.id)))
            .collect::<Vec<_>>()
            .join(" · ");
        let reading_line = match (show_e1_baseline, v_first, v_chosen) {
            (true, Some(v1), Some(vn)) => {
                let rev_line = if v1 * vn < 0.0_f64 && (vn - v1).abs() >= 1e-4_f64 {
                    " · Polarity reversal across 0.0"
                } else {
                    ""
                };
                format!(
                    "E{} {v1:+.3} → E{} {vn:+.3}{rev_line}",
                    first.epoch, chosen.epoch
                )
            }
            (_, _, Some(vn)) if chosen.epoch > first.epoch && !show_e1_baseline => {
                if first.package == chosen.package {
                    format!(
                        "Epoch {} {vn:+.3} (same package as E{})",
                        chosen.epoch, first.epoch
                    )
                } else {
                    format!(
                        "Epoch {} {vn:+.3} (same weights as E{} · metadata rewrap)",
                        chosen.epoch, first.epoch
                    )
                }
            }
            (_, _, Some(vn)) => format!("Epoch {} {vn:+.3}", chosen.epoch),
            _ => "No finite output recorded on this axis".to_owned(),
        };
        let tip = format!(
            "{abbr} = {} — {}\n{reading_line}\nClick to spotlight across portraits\n\nAxis codes: {legend}",
            title(axis),
            axis_def.meaning,
        );
        response
            .on_hover_cursor(egui::CursorIcon::Crosshair)
            .on_hover_text(tip);
    }
    hover_idx
}

fn origin(
    ui: &mut Ui,
    profile: &Profile,
    epoch: u64,
    persona_origin: Option<&PersonaOrigin>,
    action: &mut Option<Action>,
) {
    let p = theme::palette(ui);
    ui.horizontal_wrapped(|ui| {
        ui.small(format!("Starting profile by {}", profile.seed_author));
        if let Some(orig) = persona_origin {
            character::paint_persona_origin_badge(ui, orig, epoch, p);
        }
    });
    if let Some(orig) = persona_origin {
        match orig {
            PersonaOrigin::FreshSeed => {}
            PersonaOrigin::ImportedProse { source } if !source.trim().is_empty() => {
                ui.small(
                    RichText::new(format!("Imported prose source: {source}")).color(p.muted),
                );
            }
            PersonaOrigin::ImportedCompass {
                package_digest,
                source,
            } => {
                let src = if source.trim().is_empty() {
                    "external compass"
                } else {
                    source.trim()
                };
                ui.small(
                    RichText::new(format!(
                        "Imported compass from {src} · package {}",
                        character::short_digest(package_digest)
                    ))
                    .color(p.muted),
                );
            }
            _ => {}
        }
    }
    if epoch >= 1 {
        ui.label(
            RichText::new(
                "Retired seed provenance (Epoch ≥ 1): starting profile prose is archived origin history only — active choices run on numerical weights, never a ghost second system prompt.",
            )
            .size(11.0_f32)
            .color(p.muted),
        );
    }
    if !profile.seed.trim().is_empty() {
        document::markdown(ui, &profile.seed);
    }
    if ui
        .link("Original identity record")
        .on_hover_text(&profile.origin)
        .clicked()
    {
        *action = Some(Action::Inspect(profile.origin.clone()));
    }
}
