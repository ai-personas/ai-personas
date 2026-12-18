use super::*;

pub(super) fn switch_heading(ui: &mut Ui, row: &Value) {
    ui.horizontal_wrapped(|ui| {
        let heading = match row["next_model_choice"].as_str() {
            Some("rollback") => "Rollback choice",
            Some("activate") => "Activation choice",
            _ => "Model choice",
        };
        ui.label(crate::desktop::design::semibold(heading, 13.5));
        if let Some(n) = row["model_transition"]["reference"]
            .as_str()
            .and_then(|r| r.strip_prefix("experience:event-"))
            .and_then(|r| r.strip_suffix("@1"))
        {
            ui.small(format!("Switch #{n}"));
        }
    });
}

/// The choice to run a trial (or to change a question) is not a switch.
/// Conversely, the switch decision itself still received the earlier package.
pub(super) fn at_choice(
    ui: &mut Ui,
    row: &Value,
    owner: &str,
    origin: impl FnOnce() -> Return,
    action: &mut Option<Action>,
) {
    let p = theme::palette(ui);
    ui.horizontal_wrapped(|ui| {
        if let Some(epoch) = row["epoch"].as_u64() {
            theme::badge(ui, &format!("Input · epoch {epoch}"), TEAL);
            if ui.small_button("Numerical paths…").on_hover_text(s(row, "input_package")).clicked() {
                *action = Some(Action::Paths {
                    decision: s(row, "decision").into(),
                    owner: owner.into(),
                    utc: s(row, "accepted_utc").into(),
                });
            }
        } else {
            ui.weak("No active input model");
        }
        let change = &row["model_transition"];
        if let (Some(event), Some(epoch)) = (change["reference"].as_str(), change["epoch"].as_u64()) {
            let label = if change["kind"] == "rollback" { "Rolled back" } else { "Activated" };
            theme::badge(ui, &format!("{label} · epoch {epoch}"), PURPLE);
            if ui.small_button("Inspect later decisions →").on_hover_text(event).clicked() {
                // Resolve from the authorizing decision, not just the cached event number.
                *action = Some(Action::Generation {
                    owner: owner.into(),
                    decision: s(row, "decision").into(),
                    origin: origin(),
                });
            }
        } else {
            match row["next_model_choice"].as_str() {
                Some("preserve") => {
                    ui.small("Chose to keep the model");
                }
                Some("rollback") => {
                    ui.label(
                        RichText::new("Chose rollback · switch unverified")
                            .color(p.ink(theme::ACCENT)),
                    );
                }
                Some("activate") => {
                    ui.label(
                        RichText::new("Chose activation · switch unverified")
                            .color(p.ink(theme::ACCENT)),
                    );
                }
                _ => {
                    ui.weak("No model switch");
                }
            }
        }
    });
    let change = &row["model_transition"];
    let wrapper_hash = change["wrapper_digest"]
        .as_str()
        .or_else(|| change["after"].as_str())
        .or_else(|| change["model"].as_str())
        .or_else(|| change["package"].as_str())
        .or_else(|| row["input_package"].as_str())
        .unwrap_or("");
    let weight_digest = change["numerical_digest"]
        .as_str()
        .or_else(|| change["numerical"].as_str())
        .or_else(|| row["input_numerical"].as_str())
        .or_else(|| row["numerical"].as_str());
    let numerical_change = change["numerical_change"]
        .as_bool()
        .or_else(|| row["numerical_change"].as_bool());
    if !wrapper_hash.is_empty() || weight_digest.is_some() || numerical_change.is_some() {
        ui.add_space(3.0_f32);
        let (diff_lbl, diff_tone) = match numerical_change {
            Some(true) => ("Weights moved · out Δ input-dependent", TEAL),
            Some(false) => ("Metadata rewrap · weights unchanged", p.amber),
            None => ("Output diff input-dependent", p.muted),
        };
        let extra_tip = change["prior_numerical_digest"]
            .as_str()
            .or_else(|| change["prior_numerical"].as_str())
            .map(|pn| format!("Prior weight digest: {pn}"));
        crate::desktop::neural::character::paint_identity_triptych(
            ui,
            wrapper_hash,
            weight_digest,
            diff_lbl,
            diff_tone,
            extra_tip.as_deref(),
            p,
        );
    }
    ui.add_space(2.0_f32);
    ui.add(
        egui::Label::new(
            RichText::new(
                "Six-rung boundary: 1 · Weights Moved ≠ 2 · Needle Shifted ≠ 3 · Reached Live Desk ≠ 4 · Diverged Blind ≠ 5 · Craft Improved ≠ 6 · Carried to New Frontier — a question use or switch choice does not establish craft improvement or transfer.",
            )
            .size(10.5_f32)
            .color(p.muted),
        )
        .wrap(),
    );
    if row["input_package"].is_string() && row["character_use"].is_null() && row["character_use_error"].is_null() {
        ui.weak("No separate character-use record is retained for this input.");
    }
    for key in ["model_transition_error", "character_use_error"] {
        if let Some(reason) = row[key].as_str() {
            ui.colored_label(ui.visuals().error_fg_color, reason);
        }
    }
}
