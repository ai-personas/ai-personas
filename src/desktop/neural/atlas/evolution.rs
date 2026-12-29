//! Evolution signal measurement, evolved-persona collection, and shift callout card.
use super::super::{
    counted, design, excerpt, persona_color, theme, title, Color32, FeatureContract, RichText,
    Stroke, Ui, TEAL,
};
use super::{model, Atlas};
use eframe::egui;
use std::collections::BTreeMap;

/// Returns `true` strictly when a persona's active adopted epoch differs numerically
/// from Epoch 1 (`first.numerical != last.numerical`), so rollbacks back to E1 and
/// metadata-only rewraps are never counted as evolved.
pub(super) fn has_evolution(entry: &model::Entry) -> bool {
    let model::Reading::Available { epochs, .. } = &entry.reading else {
        return false;
    };
    if epochs.len() <= 1 {
        return false;
    }
    let (Some(first), Some(last)) = (epochs.first(), epochs.last()) else {
        return false;
    };
    last.epoch > first.epoch && first.numerical != last.numerical
}

/// Count evolved personas in an Atlas report using the exact numerical-drift criterion
/// (`has_evolution`), keeping the top Ensemble bar strictly consistent with the Evolution callout.
pub(super) fn count_evolved_people(report: &Atlas) -> usize {
    report.people.iter().filter(|e| has_evolution(e)).count()
}

/// Measure real `E1 -> En` divergence across adopted models in an Atlas snapshot
/// using strict distinct-weight-digest gating (metadata-only rewraps never count as weight shifts).
pub(super) fn atlas_evolution_signal(report: &Atlas) -> (bool, usize, f64) {
    let mut has_evolved_distinct = false;
    let mut reversals = 0usize;
    let mut max_abs_delta = 0.0_f64;
    for entry in &report.people {
        if !has_evolution(entry) {
            continue;
        }
        let model::Reading::Available { epochs, .. } = &entry.reading else {
            continue;
        };
        let (Some(first), Some(last)) = (epochs.first(), epochs.last()) else {
            continue;
        };
        if first.inclinations.is_empty() {
            continue;
        }
        has_evolved_distinct = true;
        for (axis, &v1) in &first.inclinations {
            let Some(&vn) = last.inclinations.get(axis) else {
                continue;
            };
            if !v1.is_finite() || !vn.is_finite() {
                continue;
            }
            let delta = (vn - v1).abs();
            if delta >= 1e-4_f64 {
                if delta > max_abs_delta {
                    max_abs_delta = delta;
                }
                if v1 * vn < 0.0_f64 {
                    reversals += 1;
                }
            }
        }
    }
    (has_evolved_distinct, reversals, max_abs_delta)
}

#[derive(Clone, Copy)]
struct RadarShift<'a> {
    idx: usize,
    id: &'a str,
    meaning: &'a str,
    v1: f64,
    vn: f64,
    delta: f64,
    reversed: bool,
}

pub(super) struct EvolvedPersona<'a> {
    name: &'a str,
    hue: Color32,
    first_epoch: u64,
    chosen_epoch: u64,
    same_package: bool,
    same_numerical: bool,
    shifts: Vec<RadarShift<'a>>,
    total_reversals: usize,
    max_abs_delta: f64,
}

pub(super) fn collect_evolved<'a>(
    visible: &[&'a model::Entry],
    pinned_epochs: &BTreeMap<String, u64>,
    cohort_colors: &BTreeMap<String, Color32>,
    contract: &'a FeatureContract,
) -> Vec<EvolvedPersona<'a>> {
    let mut evolved: Vec<EvolvedPersona<'a>> = visible
        .iter()
        .filter_map(|entry| {
            let model::Reading::Available { profile, epochs } = &entry.reading else {
                return None;
            };
            let first = epochs.first()?;
            let chosen = pinned_epochs
                .get(&entry.owner)
                .copied()
                .and_then(|n| epochs.iter().find(|e| e.epoch == n))
                .or_else(|| epochs.last())?;
            if epochs.len() <= 1 || chosen.epoch <= first.epoch {
                return None;
            }
            let distinct_weights =
                first.numerical != chosen.numerical && !first.inclinations.is_empty();
            let mut shifts: Vec<RadarShift<'a>> = if distinct_weights {
                contract
                    .outputs
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, axis)| {
                        let v1 = first.inclinations.get(&axis.id).copied()?;
                        let vn = chosen.inclinations.get(&axis.id).copied()?;
                        let delta = vn - v1;
                        (v1.is_finite()
                            && vn.is_finite()
                            && delta.is_finite()
                            && delta.abs() >= 1e-4_f64)
                            .then_some(RadarShift {
                                idx,
                                id: axis.id.as_str(),
                                meaning: axis.meaning.as_str(),
                                v1,
                                vn,
                                delta,
                                reversed: v1 * vn < 0.0_f64,
                            })
                    })
                    .collect()
            } else {
                Vec::new()
            };
            shifts.sort_by(|a, b| b.delta.abs().total_cmp(&a.delta.abs()));
            let total_reversals = shifts.iter().filter(|s| s.reversed).count();
            let max_abs_delta = shifts
                .first()
                .map(|s| s.delta.abs())
                .unwrap_or(0.0_f64);
            Some(EvolvedPersona {
                name: profile.label.as_str(),
                hue: cohort_colors
                    .get(entry.owner.trim())
                    .copied()
                    .unwrap_or_else(|| persona_color(&entry.owner)),
                first_epoch: first.epoch,
                chosen_epoch: chosen.epoch,
                same_package: first.package == chosen.package,
                same_numerical: first.numerical == chosen.numerical,
                shifts,
                total_reversals,
                max_abs_delta,
            })
        })
        .collect();
    evolved.sort_by(|a, b| {
        b.max_abs_delta
            .total_cmp(&a.max_abs_delta)
            .then_with(|| b.total_reversals.cmp(&a.total_reversals))
            .then_with(|| b.chosen_epoch.cmp(&a.chosen_epoch))
    });
    evolved
}

pub(super) fn draw_evolution_callout(
    ui: &mut Ui,
    max_w: f32,
    evolved: &[EvolvedPersona<'_>],
    baseline_probe: bool,
    focus: &mut usize,
) {
    let Some(lead) = evolved.first() else {
        return;
    };
    let p = theme::palette(ui);
    let dark = ui.visuals().dark_mode;
    let tint_base = p.ink(if lead.total_reversals > 0 {
        p.amber
    } else {
        TEAL
    });
    let has_shifts = !lead.shifts.is_empty();
    let fill = if has_shifts {
        p.panel
            .lerp_to_gamma(tint_base, if dark { 0.10_f32 } else { 0.06_f32 })
    } else {
        p.field
    };
    let gold_ink = p.ink_on(p.amber, fill);
    let teal_ink = p.ink_on(TEAL, fill);
    let accent_ink = if lead.total_reversals > 0 {
        gold_ink
    } else {
        teal_ink
    };
    let card_muted = p.ink_on(p.muted, fill);
    let border = if has_shifts {
        accent_ink.gamma_multiply(if dark { 0.44_f32 } else { 0.38_f32 })
    } else {
        p.border.gamma_multiply(0.70_f32)
    };

    let frame_resp = ui
        .scope(|ui| {
            ui.set_max_width(max_w);
            egui::Frame::new()
                .fill(fill)
                .stroke(Stroke::new(1.0_f32, border))
                .corner_radius(7)
                .inner_margin(egui::Margin {
                    left: 10,
                    right: 8,
                    top: 4,
                    bottom: 4,
                })
                .show(ui, |ui| {
                    let content_w = ui.available_width().max(0.0_f32);
                    ui.set_min_width(content_w);
                    let inner_w = (content_w - 1.0_f32).max(0.0_f32);
                    ui.spacing_mut().item_spacing.y = 2.0_f32;
                    ui.spacing_mut().interact_size.y = 15.0_f32;

                    let display_name = excerpt(lead.name, 16);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0_f32;
                        let name_resp = ui.add(
                            egui::Label::new(
                                design::semibold(display_name.as_str(), 11.5_f32)
                                    .color(p.ink_on(lead.hue, fill)),
                            )
                            .wrap_mode(egui::TextWrapMode::Extend)
                            .selectable(false),
                        );
                        if display_name != lead.name {
                            name_resp.on_hover_text(lead.name);
                        }
                        ui.add(
                            egui::Label::new(
                                design::mono_bold(
                                    format!("E{} → E{}", lead.first_epoch, lead.chosen_epoch),
                                    10.5_f32,
                                )
                                .color(accent_ink),
                            )
                            .wrap_mode(egui::TextWrapMode::Extend)
                            .selectable(false),
                        );
                        ui.add(
                            egui::Label::new(
                                RichText::new("on this situation")
                                    .size(11.0_f32)
                                    .color(card_muted),
                            )
                            .wrap_mode(egui::TextWrapMode::Extend)
                            .selectable(false),
                        );
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 5.0_f32;
                                if evolved.len() > 1 {
                                    let others = &evolved[1..];
                                    let hover = others
                                        .iter()
                                        .map(|ev| {
                                            if ev.shifts.is_empty() {
                                                format!(
                                                    "{} (E{} → E{}): no shift on this situation",
                                                    ev.name, ev.first_epoch, ev.chosen_epoch
                                                )
                                            } else {
                                                let summary = ev
                                                    .shifts
                                                    .iter()
                                                    .take(2)
                                                    .map(|sh| {
                                                        if sh.reversed {
                                                            format!(
                                                                "{} {:+.2} → {:+.2} ↔",
                                                                title(sh.id),
                                                                sh.v1,
                                                                sh.vn
                                                            )
                                                        } else {
                                                            format!(
                                                                "{} {:+.2}",
                                                                title(sh.id),
                                                                sh.delta
                                                            )
                                                        }
                                                    })
                                                    .collect::<Vec<_>>()
                                                    .join(" · ");
                                                format!(
                                                    "{} (E{} → E{}): {summary}",
                                                    ev.name, ev.first_epoch, ev.chosen_epoch
                                                )
                                            }
                                        })
                                        .collect::<Vec<_>>()
                                        .join("\n");
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(format!("+{}", others.len()))
                                                .monospace()
                                                .size(10.0_f32)
                                                .color(card_muted),
                                        )
                                        .wrap_mode(egui::TextWrapMode::Extend)
                                        .selectable(false),
                                    )
                                    .on_hover_text(hover);
                                }
                                if lead.total_reversals > 0 {
                                    let rev_text = if evolved.len() > 1 || inner_w < 320.0_f32 {
                                        format!("↔ {}", lead.total_reversals)
                                    } else {
                                        format!(
                                            "↔ {}",
                                            counted(
                                                lead.total_reversals as u64,
                                                "reversal",
                                                "reversals"
                                            )
                                        )
                                    };
                                    ui.add(
                                        egui::Label::new(
                                            design::mono_bold(rev_text, 10.0_f32).color(gold_ink),
                                        )
                                        .wrap_mode(egui::TextWrapMode::Extend)
                                        .selectable(false),
                                    )
                                    .on_hover_text(format!(
                                        "{} reversed sign between E{} and E{} on this situation",
                                        counted(
                                            lead.total_reversals as u64,
                                            "inclination axis",
                                            "inclination axes"
                                        ),
                                        lead.first_epoch,
                                        lead.chosen_epoch
                                    ));
                                }
                            },
                        );
                    });

                    if lead.shifts.is_empty() {
                        let note = if lead.same_package {
                            "Rolled back to the E1 package · Δ 0.00"
                        } else if lead.same_numerical {
                            "Same numerical parameters as E1 · Δ 0.00"
                        } else if baseline_probe {
                            "Δ 0.00 at baseline · pick a preset above to probe shifts"
                        } else {
                            "No output shift on this situation · Δ 0.00"
                        };
                        ui.add(
                            egui::Label::new(RichText::new(note).size(11.0_f32).color(card_muted))
                                .wrap()
                                .selectable(false),
                        )
                        .on_hover_text(note);
                        return;
                    }

                    let measure = |ui: &Ui, rt: &RichText| -> egui::Vec2 {
                        egui::WidgetText::from(rt.clone())
                            .into_galley(
                                ui,
                                Some(egui::TextWrapMode::Extend),
                                f32::INFINITY,
                                egui::FontSelection::Default,
                            )
                            .size()
                    };

                    struct MeasuredShift<'a> {
                        shift: RadarShift<'a>,
                        tone_ink: Color32,
                        name_rt: RichText,
                        val_rt: RichText,
                        token_size: egui::Vec2,
                    }

                    let candidates: Vec<MeasuredShift<'_>> = lead
                        .shifts
                        .iter()
                        .take(3)
                        .map(|&shift| {
                            let tone_ink = if shift.reversed {
                                gold_ink
                            } else if shift.delta >= 0.0_f64 {
                                teal_ink
                            } else {
                                p.ink_on(theme::ACCENT, fill)
                            };
                            let name_rt = design::semibold(title(shift.id), 11.0_f32)
                                .color(tone_ink);
                            let val_str = if shift.reversed {
                                format!("{:+.2} → {:+.2} ↔", shift.v1, shift.vn)
                            } else {
                                let arrow = if shift.delta >= 0.0_f64 { "↑" } else { "↓" };
                                format!("{arrow}{:+.2}", shift.delta)
                            };
                            let val_rt = if shift.reversed {
                                design::mono_bold(val_str, 10.0_f32).color(tone_ink)
                            } else {
                                RichText::new(val_str)
                                    .monospace()
                                    .size(10.5_f32)
                                    .color(tone_ink)
                            };
                            let name_sz = measure(ui, &name_rt);
                            let val_sz = measure(ui, &val_rt);
                            let token_size = egui::vec2(
                                name_sz.x + 3.0_f32 + val_sz.x + 1.0_f32,
                                name_sz.y.max(val_sz.y),
                            );
                            MeasuredShift {
                                shift,
                                tone_ink,
                                name_rt,
                                val_rt,
                                token_size,
                            }
                        })
                        .collect();

                    let item_gap = 4.0_f32;
                    let sep_rt = RichText::new("·")
                        .size(11.0_f32)
                        .color(card_muted);
                    let sep_total = measure(ui, &sep_rt).x + item_gap * 2.0_f32;

                    let visible_count = if candidates.len() >= 3 {
                        let w3 = candidates[0].token_size.x
                            + sep_total
                            + candidates[1].token_size.x
                            + sep_total
                            + candidates[2].token_size.x;
                        if w3 <= inner_w { 3 } else { 2 }
                    } else {
                        candidates.len()
                    };

                    let remaining = lead.shifts.len().saturating_sub(visible_count);
                    let more_rt = (remaining > 0).then(|| {
                        RichText::new(format!("+{remaining}"))
                            .monospace()
                            .size(10.0_f32)
                            .color(card_muted)
                    });
                    let more_w = more_rt
                        .as_ref()
                        .map(|rt| measure(ui, rt).x)
                        .unwrap_or(0.0_f32);

                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(item_gap, 2.0_f32);
                        let mut line_w = 0.0_f32;
                        for (i, item) in candidates.iter().take(visible_count).enumerate() {
                            if i > 0 {
                                let needed = sep_total + item.token_size.x;
                                if line_w + needed <= inner_w {
                                    ui.add(
                                        egui::Label::new(sep_rt.clone())
                                            .wrap_mode(egui::TextWrapMode::Extend)
                                            .selectable(false),
                                    );
                                    line_w += sep_total;
                                } else {
                                    ui.end_row();
                                    line_w = 0.0_f32;
                                }
                            }
                            let selected = *focus == item.shift.idx;
                            let token_resp = ui
                                .allocate_ui_with_layout(
                                    item.token_size,
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 3.0_f32;
                                        ui.add(
                                            egui::Label::new(item.name_rt.clone())
                                                .wrap_mode(egui::TextWrapMode::Extend)
                                                .selectable(false),
                                        );
                                        ui.add(
                                            egui::Label::new(item.val_rt.clone())
                                                .wrap_mode(egui::TextWrapMode::Extend)
                                                .selectable(false),
                                        );
                                    },
                                )
                                .response;
                            line_w += item.token_size.x;
                            let hover_text = if item.shift.reversed {
                                format!(
                                    "{}\nPolarity reversal · E{}: {:+.3} → E{}: {:+.3} (Δ {:+.3})\nClick to spotlight on radar & portraits",
                                    item.shift.meaning,
                                    lead.first_epoch,
                                    item.shift.v1,
                                    lead.chosen_epoch,
                                    item.shift.vn,
                                    item.shift.delta
                                )
                            } else {
                                format!(
                                    "{}\nE{}: {:+.3} → E{}: {:+.3} (Δ {:+.3})\nClick to spotlight on radar & portraits",
                                    item.shift.meaning,
                                    lead.first_epoch,
                                    item.shift.v1,
                                    lead.chosen_epoch,
                                    item.shift.vn,
                                    item.shift.delta
                                )
                            };
                            let hit = ui
                                .interact(
                                    token_resp.rect.expand2(egui::vec2(2.0_f32, 1.0_f32)),
                                    ui.id().with(("radar-evo-shift", item.shift.idx)),
                                    egui::Sense::click(),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(hover_text);
                            hit.widget_info(|| {
                                egui::WidgetInfo::selected(
                                    egui::WidgetType::SelectableLabel,
                                    true,
                                    selected,
                                    title(item.shift.id),
                                )
                            });
                            if selected || hit.hovered() || hit.has_focus() {
                                let r = token_resp.rect;
                                ui.painter().line_segment(
                                    [
                                        egui::pos2(r.left(), r.bottom() + 0.5_f32),
                                        egui::pos2(r.right(), r.bottom() + 0.5_f32),
                                    ],
                                    Stroke::new(
                                        if selected { 1.5_f32 } else { 1.0_f32 },
                                        if selected {
                                            item.tone_ink
                                        } else {
                                            item.tone_ink.gamma_multiply(0.65_f32)
                                        },
                                    ),
                                );
                            }
                            if hit.clicked() {
                                *focus = item.shift.idx;
                            }
                        }
                        if let Some(rt) = more_rt {
                            if line_w + item_gap + more_w <= inner_w {
                                let more_hover = lead
                                    .shifts
                                    .iter()
                                    .skip(visible_count)
                                    .map(|sh| {
                                        if sh.reversed {
                                            format!(
                                                "{}: {:+.2} → {:+.2} ↔ (Δ {:+.2})",
                                                title(sh.id),
                                                sh.v1,
                                                sh.vn,
                                                sh.delta
                                            )
                                        } else {
                                            format!(
                                                "{}: {:+.2} → {:+.2} (Δ {:+.2})",
                                                title(sh.id),
                                                sh.v1,
                                                sh.vn,
                                                sh.delta
                                            )
                                        }
                                    })
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                ui.add(
                                    egui::Label::new(rt)
                                        .wrap_mode(egui::TextWrapMode::Extend)
                                        .selectable(false),
                                )
                                .on_hover_text(more_hover);
                            }
                        }
                    });
                })
                .response
        })
        .inner;

    if has_shifts && frame_resp.rect.height() > 12.0_f32 {
        let r = frame_resp.rect;
        ui.painter().rect_filled(
            egui::Rect::from_min_max(
                egui::pos2(r.left() + 1.5_f32, r.top() + 5.0_f32),
                egui::pos2(r.left() + 4.0_f32, r.bottom() - 5.0_f32),
            ),
            1.5_f32,
            accent_ink,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ai_personas::neural::protocol::PersonaOrigin;

    fn sample_profile(label: &str) -> model::Profile {
        model::Profile {
            label: label.to_owned(),
            identity: format!("persona:{label}@1"),
            origin: "seed".to_owned(),
            persona_origin: PersonaOrigin::FreshSeed,
            compass_package: None,
            lifecycle: "active".to_owned(),
            seed: String::new(),
            seed_author: "operator".to_owned(),
        }
    }

    fn sample_epoch(epoch: u64, pkg: &str, numerical: &str) -> model::Epoch {
        model::Epoch {
            epoch,
            kind: if epoch == 1 {
                "initial_activation"
            } else {
                "activation"
            }
            .to_owned(),
            change: format!("experience:event-{epoch}@1"),
            decision: format!("experience:call-{epoch}@1"),
            reason: String::new(),
            package: format!("object:{pkg}"),
            numerical: numerical.to_owned(),
            inclinations: BTreeMap::new(),
        }
    }

    #[test]
    fn has_evolution_and_evolved_total_exclude_rollbacks_to_e1_and_rewraps() {
        let rolled_back_to_e1 = model::Entry {
            owner: "ada".to_owned(),
            reading: model::Reading::Available {
                profile: sample_profile("Ada"),
                epochs: vec![
                    sample_epoch(1, "pkg1", "num-e1"),
                    sample_epoch(2, "pkg2", "num-e2"),
                    sample_epoch(3, "pkg1", "num-e1"),
                ],
            },
        };
        let rewrap_only = model::Entry {
            owner: "lin".to_owned(),
            reading: model::Reading::Available {
                profile: sample_profile("Lin"),
                epochs: vec![
                    sample_epoch(1, "pkg1", "num-same"),
                    sample_epoch(2, "pkg2-rewrap", "num-same"),
                ],
            },
        };
        let truly_evolved = model::Entry {
            owner: "maya".to_owned(),
            reading: model::Reading::Available {
                profile: sample_profile("Maya"),
                epochs: vec![
                    sample_epoch(1, "pkg1", "num-e1"),
                    sample_epoch(2, "pkg2", "num-e2"),
                ],
            },
        };

        assert!(!has_evolution(&rolled_back_to_e1));
        assert!(!has_evolution(&rewrap_only));
        assert!(has_evolution(&truly_evolved));

        let report = Atlas {
            inputs: BTreeMap::new(),
            contract: "c".to_owned(),
            source: None,
            people: vec![rolled_back_to_e1, rewrap_only, truly_evolved],
            scope: "test",
        };
        assert_eq!(count_evolved_people(&report), 1);
    }
}
