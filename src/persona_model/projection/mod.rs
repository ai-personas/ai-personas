//! Deterministic, non-prescriptive projections of a persona's evaluated numerical
//! character state and readable named-axis parameters. Derived strictly from the
//! active feature contract, owned weights, and forward arithmetic—never from seed
//! prose, hardcoded actions, or host-selected decisions.

use super::{
    clean_zero, relu, round3, Evaluation, FeatureContract, ForwardPass, ModelPackage, Output,
    Parameter, Result, Tensor,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// Human-readable representation of a persona's own sparse parameters so the
/// persona can inspect and author named-axis revisions without computing raw
/// matrix indices.
pub fn readable_weights(package: &ModelPackage, contract: &FeatureContract) -> Result<Value> {
    package.validate(contract)?;
    let mut biases = BTreeMap::new();
    let mut direct = Vec::new();
    let mut hidden_biases = BTreeMap::new();
    let mut hidden_inputs = Vec::new();
    let mut hidden_outputs = Vec::new();

    let mut params: Vec<&Parameter> = package.parameters.iter().filter(|p| p.value != 0.0).collect();
    params.sort_by_key(|p| (p.tensor, p.row, p.column));
    let parameter_count = params.len();

    for p in params {
        match p.tensor {
            Tensor::Bias => {
                biases.insert(contract.outputs[p.row].id.clone(), p.value);
            }
            Tensor::Direct => {
                let input_idx = p.column / 2;
                let channel = if p.column % 2 == 0 { "value" } else { "known" };
                direct.push(json!({
                    "output": contract.outputs[p.row].id,
                    "input": contract.inputs[input_idx].id,
                    "channel": channel,
                    "weight": p.value,
                }));
            }
            Tensor::HiddenBias => {
                hidden_biases.insert(p.row.to_string(), p.value);
            }
            Tensor::Hidden => {
                let input_idx = p.column / 2;
                let channel = if p.column % 2 == 0 { "value" } else { "known" };
                hidden_inputs.push(json!({
                    "hidden_unit": p.row,
                    "input": contract.inputs[input_idx].id,
                    "channel": channel,
                    "weight": p.value,
                }));
            }
            Tensor::Output => {
                hidden_outputs.push(json!({
                    "output": contract.outputs[p.row].id,
                    "hidden_unit": p.column,
                    "weight": p.value,
                }));
            }
        }
    }

    let mut view = json!({
        "hidden_units": package.hidden_units,
        "parameter_count": parameter_count,
        "biases": biases,
        "direct": direct,
    });
    if package.hidden_units > 0 || !hidden_inputs.is_empty() || !hidden_outputs.is_empty() {
        view["hidden_biases"] = json!(hidden_biases);
        view["hidden_inputs"] = json!(hidden_inputs);
        view["hidden_outputs"] = json!(hidden_outputs);
    }
    Ok(view)
}

const POLE_ABS_THRESHOLD: f64 = 0.20;
const RELATIVE_CONTRAST_MIN_STD: f64 = 0.10;
const RELATIVE_CONTRAST_Z: f64 = 1.0;
const MAX_POLE_ITEMS: usize = 4;
const TENSION_MIN_SPREAD: f64 = 0.60;
pub(crate) const MAX_COMPASS_INTERPRETATION_CHARS: usize = 120;

fn finite_or_zero(v: f64) -> f64 {
    if v.is_finite() {
        clean_zero(v)
    } else {
        0.0
    }
}

fn output_preactivation(o: &Output) -> f64 {
    let sum = o.bias + o.direct + o.interaction;
    if sum.is_finite() {
        clean_zero(sum)
    } else {
        finite_or_zero(o.value)
    }
}

pub(crate) fn compact_interpretation(raw: &str) -> String {
    let mut collapsed = String::new();
    for word in raw.split_whitespace() {
        if !collapsed.is_empty() {
            collapsed.push(' ');
        }
        collapsed.push_str(word);
    }
    if collapsed.chars().count() <= MAX_COMPASS_INTERPRETATION_CHARS {
        return collapsed;
    }
    let mut out: String = collapsed
        .chars()
        .take(MAX_COMPASS_INTERPRETATION_CHARS.saturating_sub(3))
        .collect();
    let trimmed_len = out.trim_end_matches(' ').len();
    out.truncate(trimmed_len);
    out.push_str("...");
    out
}

struct AxisReading<'a> {
    axis: &'a str,
    base: f64,
    now: f64,
    delta: f64,
    preactivation: f64,
}

#[derive(Clone, Copy)]
struct PoleEntry<'a> {
    value: f64,
    axis: &'a str,
    relative: bool,
}

fn collect_axis_readings<'a>(
    contract: &'a FeatureContract,
    baseline: &Evaluation,
    active_eval: &Evaluation,
) -> Vec<AxisReading<'a>> {
    contract
        .outputs
        .iter()
        .map(|axis| {
            let base_out = baseline.outputs.get(&axis.id);
            let active_out = active_eval.outputs.get(&axis.id).or(base_out);
            let base = base_out.map(|o| finite_or_zero(o.value)).unwrap_or(0.0);
            let now = active_out.map(|o| finite_or_zero(o.value)).unwrap_or(base);
            let preactivation = active_out.map(output_preactivation).unwrap_or(now);
            let delta = finite_or_zero(now - base);
            AxisReading {
                axis: axis.id.as_str(),
                base,
                now,
                delta,
                preactivation,
            }
        })
        .collect()
}

fn build_inclinations_from_readings(
    readings: &[AxisReading<'_>],
) -> serde_json::Map<String, Value> {
    let mut inclinations = serde_json::Map::new();
    for r in readings {
        let now_r = round3(r.now);
        let base_r = round3(r.base);
        let delta_r = round3(now_r - base_r);
        let mut entry = serde_json::Map::new();
        entry.insert("value".into(), json!(now_r));
        entry.insert("baseline".into(), json!(base_r));
        if delta_r != 0.0 {
            entry.insert("delta".into(), json!(delta_r));
        }
        inclinations.insert(r.axis.to_owned(), Value::Object(entry));
    }
    inclinations
}

fn compute_poles_and_tensions<'a>(
    axes: &[(f64, f64, &'a str)],
    max_tension_pairs: usize,
) -> (Vec<PoleEntry<'a>>, Vec<PoleEntry<'a>>, Vec<Value>) {
    let mut all_desc = axes.to_vec();
    all_desc.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| b.1.total_cmp(&a.1))
            .then_with(|| a.2.cmp(b.2))
    });
    let mut all_asc = axes.to_vec();
    all_asc.sort_by(|a, b| {
        a.0.total_cmp(&b.0)
            .then_with(|| a.1.total_cmp(&b.1))
            .then_with(|| a.2.cmp(b.2))
    });

    let n = all_desc.len() as f64;
    let mean = if all_desc.is_empty() {
        0.0
    } else {
        all_desc.iter().map(|(v, _, _)| *v).sum::<f64>() / n
    };
    let std = if all_desc.is_empty() {
        0.0
    } else {
        let var = all_desc
            .iter()
            .map(|(v, _, _)| {
                let d = *v - mean;
                d * d
            })
            .sum::<f64>()
            / n;
        var.sqrt()
    };
    let has_spread = std >= RELATIVE_CONTRAST_MIN_STD;

    let dominant_poles: Vec<PoleEntry<'a>> = all_desc
        .iter()
        .copied()
        .filter_map(|(v, _, axis)| {
            let is_abs_dom = v >= POLE_ABS_THRESHOLD;
            let z = if has_spread { (v - mean) / std } else { 0.0 };
            let is_rel_dom = has_spread && z >= RELATIVE_CONTRAST_Z && v > -POLE_ABS_THRESHOLD;
            if is_abs_dom || is_rel_dom {
                Some(PoleEntry {
                    value: v,
                    axis,
                    relative: !is_abs_dom,
                })
            } else {
                None
            }
        })
        .take(MAX_POLE_ITEMS)
        .collect();

    let restrained_poles: Vec<PoleEntry<'a>> = all_asc
        .iter()
        .copied()
        .filter_map(|(v, _, axis)| {
            let is_abs_res = v <= -POLE_ABS_THRESHOLD;
            let z = if has_spread { (v - mean) / std } else { 0.0 };
            let is_rel_res = has_spread && z <= -RELATIVE_CONTRAST_Z && v < POLE_ABS_THRESHOLD;
            if is_abs_res || is_rel_res {
                Some(PoleEntry {
                    value: v,
                    axis,
                    relative: !is_abs_res,
                })
            } else {
                None
            }
        })
        .take(MAX_POLE_ITEMS)
        .collect();

    let mut profile_tensions: Vec<Value> = Vec::new();
    let max_pairs = max_tension_pairs.min(all_desc.len() / 2);
    for i in 0..max_pairs {
        let (top_val, _, top_axis) = all_desc[i];
        let (bottom_val, _, bottom_axis) = all_asc[i];
        let spread = top_val - bottom_val;
        if top_axis != bottom_axis && spread >= TENSION_MIN_SPREAD {
            profile_tensions.push(json!({
                "top_axis": top_axis,
                "top_value": round3(top_val),
                "bottom_axis": bottom_axis,
                "bottom_value": round3(bottom_val),
                "spread": round3(spread),
            }));
        }
    }

    (dominant_poles, restrained_poles, profile_tensions)
}

fn format_poles(items: &[PoleEntry<'_>]) -> Vec<Value> {
    items
        .iter()
        .map(|item| {
            if item.relative {
                json!({"axis": item.axis, "value": round3(item.value), "relative": true})
            } else {
                json!({"axis": item.axis, "value": round3(item.value)})
            }
        })
        .collect()
}

fn steering_profile_inner(
    readings: &[AxisReading<'_>],
    contextual: bool,
    driver_ctx: Option<(&ModelPackage, &FeatureContract, &Evaluation, &Evaluation)>,
) -> Value {
    let all_axes: Vec<(f64, f64, &str)> = readings
        .iter()
        .map(|r| (r.now, r.preactivation, r.axis))
        .collect();
    let (dominant_poles, restrained_poles, profile_tensions) =
        compute_poles_and_tensions(&all_axes, 2);

    let mut situational_shifts: Vec<(f64, &str, Value)> = Vec::new();
    if contextual {
        for r in readings {
            if r.delta.abs() >= 0.03 {
                let base_r = round3(r.base);
                let now_r = round3(r.now);
                let delta_r = round3(now_r - base_r);
                let mut entry = json!({
                    "axis": r.axis,
                    "baseline": base_r,
                    "value": now_r,
                    "delta": delta_r,
                });
                if is_sign_reversal(r.base, r.now) {
                    entry["reversed"] = json!(true);
                }
                situational_shifts.push((r.delta.abs(), r.axis, entry));
            }
        }
        situational_shifts.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        situational_shifts.truncate(4);
        if let Some((package, contract, baseline, active_eval)) = driver_ctx {
            if let (Ok(cp), Ok(bp)) = (
                package.forward(contract, &active_eval.appraisal),
                package.forward(contract, &baseline.appraisal),
            ) {
                for (abs_delta, axis, entry) in &mut situational_shifts {
                    if *abs_delta >= 0.05 {
                        let mut drivers =
                            shift_drivers_from_passes(package, contract, &cp, &bp, axis, true);
                        drivers.truncate(3);
                        if !drivers.is_empty() {
                            entry["driven_by"] = json!(drivers);
                        }
                    }
                }
            }
        }
    }

    let mut profile = json!({
        "dominant_poles": format_poles(&dominant_poles),
        "restrained_poles": format_poles(&restrained_poles),
        "profile_tensions": profile_tensions,
    });
    if !situational_shifts.is_empty() {
        profile["situational_shifts"] = Value::Array(
            situational_shifts.into_iter().map(|(_, _, v)| v).collect(),
        );
    }
    profile
}

fn steering_profile_from_readings(readings: &[AxisReading<'_>], contextual: bool) -> Value {
    steering_profile_inner(readings, contextual, None)
}

/// Steering profile for live `tray_1_compass` including concise top `driven_by`
/// attributions on contextual shifts (`|delta| >= 0.05`). Never used by
/// `blind_twin_compass`, which must keep weight values blinded.
pub(crate) fn tray_1_steering_profile(
    package: &ModelPackage,
    contract: &FeatureContract,
    baseline: &Evaluation,
    active_eval: &Evaluation,
    contextual: bool,
) -> Value {
    let readings = collect_axis_readings(contract, baseline, active_eval);
    steering_profile_inner(
        &readings,
        contextual,
        Some((package, contract, baseline, active_eval)),
    )
}

/// Compact, deterministic behavioral contrast geometry derived strictly from
/// evaluated inclinations (and baseline-to-current shifts when contextual).
/// Safe for both live `tray_1_compass` and blinded `blind_twin_compass`.
pub fn steering_profile(
    contract: &FeatureContract,
    baseline: &Evaluation,
    active_eval: &Evaluation,
    contextual: bool,
) -> Value {
    let readings = collect_axis_readings(contract, baseline, active_eval);
    steering_profile_from_readings(&readings, contextual)
}

/// Strictly blinded compass projection for matched blind-twin assessment arms.
/// Emits ONLY `{basis, weather: {status, features (value & known ONLY — zero
/// evidence handles or interpretation prose)}, inclinations: {axis: {value,
/// baseline, delta?}}, steering_profile}` — stripping `package`, `weight_digest`,
/// `epoch`, and `wired_inputs` so blind twin arms never leak which weights were edited.
pub fn blind_twin_compass(
    contract: &FeatureContract,
    base_eval: &Evaluation,
    contextual_eval: Option<&Evaluation>,
    weather_status: &str,
) -> Value {
    let basis = if contextual_eval.is_some() {
        "contextual"
    } else {
        "baseline_all_unknown"
    };

    let mut features = serde_json::Map::new();
    if let Some(eval) = contextual_eval {
        for (axis_id, feat) in &eval.appraisal.features {
            if let Some(val) = feat.value {
                features.insert(
                    axis_id.clone(),
                    json!({
                        "value": round3(val),
                        "known": true,
                    }),
                );
            }
        }
    }

    let active_eval = contextual_eval.unwrap_or(base_eval);
    let readings = collect_axis_readings(contract, base_eval, active_eval);
    let inclinations = build_inclinations_from_readings(&readings);
    let profile = steering_profile_from_readings(&readings, contextual_eval.is_some());

    json!({
        "basis": basis,
        "weather": {
            "status": weather_status,
            "features": Value::Object(features),
        },
        "inclinations": Value::Object(inclinations),
        "steering_profile": profile,
    })
}

/// Canonical Tray 1 (`compass`) projection emitting one zero-duplication JSON
/// object combining package identity, active weather inputs (including concise
/// `interpretation` capped at 120 chars), evaluated inclinations against
/// baseline, `steering_profile` (with top `driven_by` attributions), and wired
/// input-to-output connections.
#[allow(clippy::too_many_arguments)]
pub fn tray_1_compass(
    package: &ModelPackage,
    contract: &FeatureContract,
    epoch: u64,
    baseline: &Evaluation,
    contextual: Option<&Evaluation>,
    weather_status: &str,
    changed_dependencies: &[Value],
    evaluation_ref: Option<&str>,
    recorded_at_unix: Option<i64>,
) -> Value {
    tray_1_compass_with_age(
        package,
        contract,
        epoch,
        baseline,
        contextual,
        weather_status,
        changed_dependencies,
        evaluation_ref,
        recorded_at_unix,
        None,
    )
}

/// Canonical Tray 1 (`compass`) projection with optional `appraisal_age_decisions`
/// (accepted decisions elapsed since the active contextual appraisal was recorded).
#[allow(clippy::too_many_arguments)]
pub fn tray_1_compass_with_age(
    package: &ModelPackage,
    contract: &FeatureContract,
    epoch: u64,
    baseline: &Evaluation,
    contextual: Option<&Evaluation>,
    weather_status: &str,
    changed_dependencies: &[Value],
    evaluation_ref: Option<&str>,
    recorded_at_unix: Option<i64>,
    appraisal_age_decisions: Option<u64>,
) -> Value {
    let package_digest = package
        .digest()
        .unwrap_or_else(|_| baseline.model.clone());
    let weight_digest = package.numerical_digest(contract).ok();
    let basis = if contextual.is_some() {
        "contextual"
    } else {
        "baseline_all_unknown"
    };

    let mut features = serde_json::Map::new();
    if let Some(eval) = contextual {
        for (axis_id, feat) in &eval.appraisal.features {
            if let Some(val) = feat.value {
                features.insert(
                    axis_id.clone(),
                    json!({
                        "value": round3(val),
                        "known": true,
                        "evidence": feat.evidence,
                        "interpretation": compact_interpretation(&feat.interpretation),
                    }),
                );
            }
        }
    }

    let mut weather = json!({
        "status": weather_status,
        "reference": evaluation_ref,
        "recorded_at_unix": recorded_at_unix,
        "features": Value::Object(features),
        "omitted_inputs": "unknown (0.00, known=0)",
        "changed_dependencies": changed_dependencies,
    });
    if let Some(age) = appraisal_age_decisions.filter(|_| contextual.is_some()) {
        weather["appraisal_age_decisions"] = json!(age);
    }

    let active_eval = contextual.unwrap_or(baseline);
    let readings = collect_axis_readings(contract, baseline, active_eval);
    let inclinations = build_inclinations_from_readings(&readings);
    let profile = steering_profile_inner(
        &readings,
        contextual.is_some(),
        Some((package, contract, baseline, active_eval)),
    );

    let wired_inputs: BTreeMap<String, Vec<String>> = package
        .appraisal_connections(contract)
        .unwrap_or_default()
        .into_iter()
        .map(|(input, outputs)| (input, outputs.into_iter().collect()))
        .collect();

    json!({
        "package": package_digest,
        "weight_digest": weight_digest,
        "epoch": epoch,
        "basis": basis,
        "weather": weather,
        "inclinations": Value::Object(inclinations),
        "steering_profile": profile,
        "wired_inputs": wired_inputs,
    })
}

/// Numerical character projection incorporating optional prior evaluation history
/// (for fresh `recent_shifts`) and `appraisal_age_decisions` (decisions elapsed
/// since the current contextual appraisal was recorded).
#[allow(clippy::too_many_arguments)]
pub fn character_state_with_history(
    package: &ModelPackage,
    contract: &FeatureContract,
    current: &Evaluation,
    baseline: &Evaluation,
    contextual: bool,
    previous: Option<&Evaluation>,
    appraisal_age_decisions: Option<u64>,
) -> Result<Value> {
    let connections = package.appraisal_connections(contract)?;

    let mut strong_positive: Vec<(f64, &str)> = Vec::new();
    let mut moderate_positive: Vec<(f64, &str)> = Vec::new();
    let mut balanced: Vec<(f64, &str)> = Vec::new();
    let mut moderate_negative: Vec<(f64, &str)> = Vec::new();
    let mut strong_negative: Vec<(f64, &str)> = Vec::new();
    let mut all_axes: Vec<(f64, f64, &str)> = Vec::with_capacity(current.outputs.len());

    for (axis, output) in &current.outputs {
        let v = finite_or_zero(output.value);
        all_axes.push((v, output_preactivation(output), axis.as_str()));
        if v >= 0.70 {
            strong_positive.push((v, axis.as_str()));
        } else if v >= 0.20 {
            moderate_positive.push((v, axis.as_str()));
        } else if v <= -0.70 {
            strong_negative.push((v, axis.as_str()));
        } else if v <= -0.20 {
            moderate_negative.push((v, axis.as_str()));
        } else {
            balanced.push((v, axis.as_str()));
        }
    }
    strong_positive.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    moderate_positive.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    balanced.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    moderate_negative.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    strong_negative.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(b.1)));

    let (dominant_poles, restrained_poles, tensions) = compute_poles_and_tensions(&all_axes, 3);

    let format_band = |items: &[(f64, &str)]| -> Vec<Value> {
        items
            .iter()
            .map(|(v, axis)| json!({"axis": axis, "value": round3(*v)}))
            .collect()
    };

    let pkg_digest = if contextual || previous.is_some() {
        Some(package.digest()?)
    } else {
        None
    };
    let cur_matches_pkg = pkg_digest
        .as_deref()
        .is_some_and(|d| current.model == d && current.contract == package.contract);
    let cur_pass = if cur_matches_pkg {
        Some(package.forward(contract, &current.appraisal)?)
    } else {
        None
    };
    let base_pass = if contextual
        && cur_matches_pkg
        && pkg_digest.as_deref() == Some(baseline.model.as_str())
        && baseline.contract == package.contract
    {
        Some(package.forward(contract, &baseline.appraisal)?)
    } else {
        None
    };

    let mut shifts: Vec<(f64, &str, Value)> = Vec::new();
    if contextual {
        for (axis, output) in &current.outputs {
            let base_out = baseline.outputs.get(axis);
            let base = base_out.map(|o| o.value).unwrap_or(0.0);
            let delta = output.value - base;
            if delta.abs() >= 0.01 {
                let mut entry = json!({
                    "axis": axis,
                    "baseline": round3(base),
                    "current": round3(output.value),
                    "delta": round3(delta),
                    "reversed_from_baseline": is_sign_reversal(base, output.value),
                });
                if delta.abs() >= 0.05 {
                    let drivers = match (cur_pass.as_ref(), base_pass.as_ref()) {
                        (Some(cp), Some(bp)) => {
                            shift_drivers_from_passes(package, contract, cp, bp, axis, true)
                        }
                        _ => model_change_drivers(
                            package,
                            contract,
                            cur_pass.as_ref(),
                            axis,
                            output,
                            base_out,
                        ),
                    };
                    entry["driven_by"] = json!(drivers);
                }
                shifts.push((delta.abs(), axis.as_str(), entry));
            }
        }
        shifts.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    }

    let prev_matches_baseline = previous.is_some_and(|prev| {
        prev.outputs.len() == baseline.outputs.len()
            && baseline.outputs.iter().all(|(axis, base_out)| {
                prev.outputs
                    .get(axis)
                    .is_some_and(|p| (p.value - base_out.value).abs() < 1e-9)
            })
    });

    let mut recent_shifts: Vec<(f64, &str, Value)> = Vec::new();
    if let Some(prev) = previous {
        let prev_pass = if !prev_matches_baseline
            && cur_matches_pkg
            && pkg_digest.as_deref() == Some(prev.model.as_str())
            && prev.contract == package.contract
        {
            package.forward(contract, &prev.appraisal).ok()
        } else {
            None
        };
        for (axis, output) in &current.outputs {
            let prev_out = prev.outputs.get(axis);
            let prev_val = prev_out.map(|o| o.value).unwrap_or(0.0);
            let delta = output.value - prev_val;
            if delta.abs() >= 0.03 {
                let mut entry = json!({
                    "axis": axis,
                    "previous": round3(prev_val),
                    "current": round3(output.value),
                    "delta": round3(delta),
                    "reversed_from_previous": is_sign_reversal(prev_val, output.value),
                });
                if !prev_matches_baseline && delta.abs() >= 0.05 {
                    let drivers = match (cur_pass.as_ref(), prev_pass.as_ref()) {
                        (Some(cp), Some(pp)) => {
                            shift_drivers_from_passes(package, contract, cp, pp, axis, false)
                        }
                        _ => model_change_drivers(
                            package,
                            contract,
                            cur_pass.as_ref(),
                            axis,
                            output,
                            prev_out,
                        ),
                    };
                    entry["driven_by"] = json!(drivers);
                }
                recent_shifts.push((delta.abs(), axis.as_str(), entry));
            }
        }
        recent_shifts.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        recent_shifts.truncate(5);
    }

    let mut affect = serde_json::Map::new();
    if contextual {
        for key in ["valence", "arousal", "dominance"] {
            if let Some(feat) = current.appraisal.features.get(key) {
                if let Some(val) = feat.value {
                    let outputs: Vec<&str> = connections
                        .get(key)
                        .map(|set| set.iter().map(String::as_str).collect())
                        .unwrap_or_default();
                    affect.insert(
                        key.into(),
                        json!({
                            "value": round3(val),
                            "interpretation": feat.interpretation,
                            "coupled_outputs": outputs,
                            "network_coupled": !outputs.is_empty(),
                        }),
                    );
                }
            }
        }
    }

    let effective_age = if contextual {
        appraisal_age_decisions
    } else {
        None
    };

    let summary = build_summary(
        contextual,
        &dominant_poles,
        &restrained_poles,
        &tensions,
        &affect,
        &shifts,
        &recent_shifts,
        prev_matches_baseline,
        effective_age,
    );

    let mut state = json!({
        "basis": if contextual { "contextual" } else { "baseline" },
        "summary": summary,
        "inclinations": current.inclinations().into_iter().map(|(k, v)| (k, round3(v))).collect::<BTreeMap<_, _>>(),
        "dominant_poles": format_poles(&dominant_poles),
        "restrained_poles": format_poles(&restrained_poles),
        "profile_tensions": tensions,
        "bands": {
            "strong_drives": format_band(&strong_positive),
            "moderate_leanings": format_band(&moderate_positive),
            "balanced": format_band(&balanced),
            "moderate_restraint": format_band(&moderate_negative),
            "strong_restraint": format_band(&strong_negative),
        },
    });
    if !shifts.is_empty() {
        state["situational_shifts"] = Value::Array(shifts.into_iter().map(|(_, _, v)| v).collect());
    }
    if !recent_shifts.is_empty() {
        state["recent_shifts"] =
            Value::Array(recent_shifts.into_iter().map(|(_, _, v)| v).collect());
    }
    if !affect.is_empty() {
        state["modeled_affect"] = Value::Object(affect);
    }
    if let Some(age) = effective_age {
        state["appraisal_age_decisions"] = json!(age);
    }
    Ok(state)
}

fn is_sign_reversal(from: f64, current: f64) -> bool {
    from.abs() >= 0.05 && current.abs() >= 0.05 && (from * current) < 0.0
}

fn hidden_unit_input_deltas(
    package: &ModelPackage,
    contract: &FeatureContract,
    cur_pass: &ForwardPass,
    ref_pass: &ForwardPass,
    unit: usize,
    is_baseline: bool,
) -> String {
    let mut active: Vec<(f64, String)> = Vec::new();
    let mut fallback: Vec<(f64, String)> = Vec::new();
    for p in package
        .parameters
        .iter()
        .filter(|p| p.tensor == Tensor::Hidden && p.row == unit && p.value != 0.0)
    {
        let cur_x = cur_pass.input[p.column];
        let ref_x = ref_pass.input[p.column];
        let dprod = p.value * (cur_x - ref_x);
        if dprod.abs() <= 1e-6 {
            continue;
        }
        let input_id = &contract.inputs[p.column / 2].id;
        let ch = if p.column % 2 == 0 { "" } else { ".known" };
        let desc = if is_baseline && ref_x == 0.0 {
            format!(
                "{input_id}{ch} {}×{}",
                fmt_compact(cur_x),
                fmt_compact(p.value)
            )
        } else {
            format!(
                "{input_id}{ch} {}->{}×{}",
                fmt_compact(ref_x),
                fmt_compact(cur_x),
                fmt_compact(p.value)
            )
        };
        if dprod.abs() >= 0.005 {
            active.push((dprod.abs(), desc));
        } else {
            fallback.push((dprod.abs(), desc));
        }
    }
    let mut chosen = if active.is_empty() { fallback } else { active };
    chosen.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    chosen
        .into_iter()
        .take(3)
        .map(|(_, s)| s)
        .collect::<Vec<_>>()
        .join(", ")
}

fn shift_drivers_from_passes(
    package: &ModelPackage,
    contract: &FeatureContract,
    cur_pass: &ForwardPass,
    ref_pass: &ForwardPass,
    axis: &str,
    is_baseline: bool,
) -> Vec<String> {
    let Some(row) = contract.outputs.iter().position(|a| a.id == axis) else {
        return Vec::new();
    };
    let mut terms: Vec<(f64, String)> = Vec::new();
    let mut fallback: Vec<(f64, String)> = Vec::new();
    for p in package
        .parameters
        .iter()
        .filter(|p| p.value != 0.0 && p.row == row)
    {
        match p.tensor {
            Tensor::Direct => {
                let cur_x = cur_pass.input[p.column];
                let ref_x = ref_pass.input[p.column];
                let dprod = p.value * (cur_x - ref_x);
                if dprod.abs() <= 1e-6 {
                    continue;
                }
                let input_id = &contract.inputs[p.column / 2].id;
                let ch = if p.column % 2 == 0 { "" } else { ".known" };
                let fmt_term = |precise: bool| {
                    let prod_str = if precise {
                        fmt_signed3(dprod)
                    } else {
                        fmt_signed2(dprod)
                    };
                    if is_baseline && ref_x == 0.0 {
                        format!(
                            "{input_id}{ch} ({}) × w({}) = {prod_str}",
                            fmt_compact(cur_x),
                            fmt_compact(p.value)
                        )
                    } else {
                        format!(
                            "{input_id}{ch} ({} -> {}) × w({}) = {prod_str}",
                            fmt_compact(ref_x),
                            fmt_compact(cur_x),
                            fmt_compact(p.value)
                        )
                    }
                };
                if dprod.abs() >= 0.005 {
                    terms.push((dprod.abs(), fmt_term(false)));
                } else {
                    fallback.push((dprod.abs(), fmt_term(true)));
                }
            }
            Tensor::Output => {
                let cur_act = relu(cur_pass.hidden_sums[p.column]);
                let ref_act = relu(ref_pass.hidden_sums[p.column]);
                let dprod = p.value * (cur_act - ref_act);
                if dprod.abs() <= 1e-6 {
                    continue;
                }
                let input_summary = hidden_unit_input_deltas(
                    package,
                    contract,
                    cur_pass,
                    ref_pass,
                    p.column,
                    is_baseline,
                );
                let via = if input_summary.is_empty() {
                    String::new()
                } else {
                    format!(" [{input_summary}]")
                };
                let act_str = if is_baseline && ref_act == 0.0 {
                    format!("act {:.2}", cur_act)
                } else {
                    format!("act {:.2} -> {:.2}", ref_act, cur_act)
                };
                let fmt_term = |precise: bool| {
                    let prod_str = if precise {
                        fmt_signed3(dprod)
                    } else {
                        fmt_signed2(dprod)
                    };
                    format!(
                        "hidden[{}]{via} ({act_str}) × w({}) = {prod_str}",
                        p.column,
                        fmt_compact(p.value)
                    )
                };
                if dprod.abs() >= 0.005 {
                    terms.push((dprod.abs(), fmt_term(false)));
                } else {
                    fallback.push((dprod.abs(), fmt_term(true)));
                }
            }
            _ => {}
        }
    }
    let mut chosen = if terms.is_empty() { fallback } else { terms };
    chosen.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    chosen.into_iter().take(4).map(|(_, s)| s).collect()
}

fn active_current_direct_summary(
    package: &ModelPackage,
    contract: &FeatureContract,
    pass: &ForwardPass,
    row: usize,
) -> String {
    let mut active: Vec<(f64, String)> = Vec::new();
    let mut fallback: Vec<(f64, String)> = Vec::new();
    for p in package
        .parameters
        .iter()
        .filter(|p| p.tensor == Tensor::Direct && p.row == row && p.value != 0.0)
    {
        let x = pass.input[p.column];
        let prod = p.value * x;
        if prod.abs() <= 1e-6 {
            continue;
        }
        let input_id = &contract.inputs[p.column / 2].id;
        let ch = if p.column % 2 == 0 { "" } else { ".known" };
        let desc = format!("{input_id}{ch} {}×{}", fmt_compact(x), fmt_compact(p.value));
        if prod.abs() >= 0.005 {
            active.push((prod.abs(), desc));
        } else {
            fallback.push((prod.abs(), desc));
        }
    }
    let mut chosen = if active.is_empty() { fallback } else { active };
    chosen.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    chosen
        .into_iter()
        .take(2)
        .map(|(_, s)| s)
        .collect::<Vec<_>>()
        .join(", ")
}

fn active_current_hidden_summary(
    package: &ModelPackage,
    contract: &FeatureContract,
    pass: &ForwardPass,
    row: usize,
) -> String {
    let mut active: Vec<(f64, String)> = Vec::new();
    let mut fallback: Vec<(f64, String)> = Vec::new();
    for p in package
        .parameters
        .iter()
        .filter(|p| p.tensor == Tensor::Output && p.row == row && p.value != 0.0)
    {
        let act = relu(pass.hidden_sums[p.column]);
        let prod = p.value * act;
        if prod.abs() <= 1e-6 {
            continue;
        }
        let mut h_inputs: Vec<(f64, String)> = Vec::new();
        for hp in package
            .parameters
            .iter()
            .filter(|hp| hp.tensor == Tensor::Hidden && hp.row == p.column && hp.value != 0.0)
        {
            let x = pass.input[hp.column];
            let hprod = hp.value * x;
            if hprod.abs() >= 0.005 {
                let input_id = &contract.inputs[hp.column / 2].id;
                let ch = if hp.column % 2 == 0 { "" } else { ".known" };
                h_inputs.push((
                    hprod.abs(),
                    format!("{input_id}{ch} {}×{}", fmt_compact(x), fmt_compact(hp.value)),
                ));
            }
        }
        h_inputs.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let inputs_str = h_inputs
            .into_iter()
            .take(2)
            .map(|(_, s)| s)
            .collect::<Vec<_>>()
            .join(", ");
        let via = if inputs_str.is_empty() {
            String::new()
        } else {
            format!(" [{inputs_str}]")
        };
        let desc = format!(
            "hidden[{}]{via} act {:.2}×{}",
            p.column,
            act,
            fmt_compact(p.value)
        );
        if prod.abs() >= 0.005 {
            active.push((prod.abs(), desc));
        } else {
            fallback.push((prod.abs(), desc));
        }
    }
    let mut chosen = if active.is_empty() { fallback } else { active };
    chosen.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    chosen
        .into_iter()
        .take(2)
        .map(|(_, s)| s)
        .collect::<Vec<_>>()
        .join("; ")
}

fn model_change_drivers(
    package: &ModelPackage,
    contract: &FeatureContract,
    cur_pass: Option<&ForwardPass>,
    axis: &str,
    cur_out: &Output,
    prev_out: Option<&Output>,
) -> Vec<String> {
    let (prev_bias, prev_direct, prev_interaction) = prev_out
        .map(|o| (o.bias, o.direct, o.interaction))
        .unwrap_or((0.0, 0.0, 0.0));
    let row = contract.outputs.iter().position(|a| a.id == axis);
    let mut terms: Vec<(f64, String)> = Vec::new();
    let mut fallback: Vec<(f64, String)> = Vec::new();

    let mut push_component = |label: &str, prev_v: f64, cur_v: f64, detail: String| {
        let delta = cur_v - prev_v;
        if delta.abs() <= 1e-6 {
            return;
        }
        let suffix = if detail.is_empty() {
            String::new()
        } else {
            format!(" [now: {detail}]")
        };
        let fmt_comp = |precise: bool| {
            let d = if precise {
                fmt_signed3(delta)
            } else {
                fmt_signed2(delta)
            };
            format!(
                "{label} ({} -> {}) = {d}{suffix}",
                fmt_signed2(prev_v),
                fmt_signed2(cur_v)
            )
        };
        if delta.abs() >= 0.005 {
            terms.push((delta.abs(), fmt_comp(false)));
        } else {
            fallback.push((delta.abs(), fmt_comp(true)));
        }
    };

    push_component("bias", prev_bias, cur_out.bias, String::new());
    let direct_detail = match (cur_pass, row) {
        (Some(pass), Some(r)) => active_current_direct_summary(package, contract, pass, r),
        _ => String::new(),
    };
    push_component("direct", prev_direct, cur_out.direct, direct_detail);
    let hidden_detail = match (cur_pass, row) {
        (Some(pass), Some(r)) => active_current_hidden_summary(package, contract, pass, r),
        _ => String::new(),
    };
    push_component(
        "hidden",
        prev_interaction,
        cur_out.interaction,
        hidden_detail,
    );

    let mut chosen = if terms.is_empty() { fallback } else { terms };
    chosen.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    chosen.into_iter().take(4).map(|(_, s)| s).collect()
}

#[allow(clippy::too_many_arguments)]
fn build_summary(
    contextual: bool,
    dominant: &[PoleEntry<'_>],
    restrained: &[PoleEntry<'_>],
    tensions: &[Value],
    affect: &serde_json::Map<String, Value>,
    shifts: &[(f64, &str, Value)],
    recent_shifts: &[(f64, &str, Value)],
    prev_matches_baseline: bool,
    appraisal_age_decisions: Option<u64>,
) -> String {
    let fmt_poles = |items: &[PoleEntry<'_>]| -> String {
        items
            .iter()
            .map(|p| format!("{} ({})", p.axis, fmt_signed2(p.value)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let format_pole_section =
        |items: &[PoleEntry<'_>], label: &str, rel_label: &str, rel_tag: &str| -> String {
            if items.iter().all(|p| p.relative) {
                format!("{rel_label}: {}.", fmt_poles(items))
            } else {
                let formatted = items
                    .iter()
                    .map(|p| {
                        if p.relative {
                            format!("{} ({}, {rel_tag})", p.axis, fmt_signed2(p.value))
                        } else {
                            format!("{} ({})", p.axis, fmt_signed2(p.value))
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{label}: {formatted}.")
            }
        };
    let mut parts = Vec::new();
    parts.push(if contextual {
        "Active contextual character state:".to_owned()
    } else {
        "Active baseline character state (all situational inputs currently unknown):".to_owned()
    });
    if !dominant.is_empty() {
        parts.push(format_pole_section(
            dominant,
            "Dominant poles",
            "Relatively dominant poles",
            "relative high",
        ));
    }
    if !restrained.is_empty() {
        parts.push(format_pole_section(
            restrained,
            "Restrained poles",
            "Relatively restrained poles",
            "relative low",
        ));
    }
    if dominant.is_empty() && restrained.is_empty() {
        parts.push("All inclinations are currently balanced near neutral (within ±0.20).".to_owned());
    }
    if let Some(top) = tensions.first() {
        if let (Some(top_axis), Some(top_val), Some(bottom_axis), Some(bottom_val), Some(spread)) = (
            top["top_axis"].as_str(),
            top["top_value"].as_f64(),
            top["bottom_axis"].as_str(),
            top["bottom_value"].as_f64(),
            top["spread"].as_f64(),
        ) {
            parts.push(format!(
                "Top tension: {top_axis} ({}) vs {bottom_axis} ({}) (spread {spread:.2}).",
                fmt_signed2(top_val),
                fmt_signed2(bottom_val)
            ));
        }
    }
    if !affect.is_empty() {
        let affect_parts: Vec<String> = ["valence", "arousal", "dominance"]
            .into_iter()
            .filter_map(|key| {
                let entry = affect.get(key)?;
                let val = entry["value"].as_f64()?;
                let outputs: Vec<&str> = entry["coupled_outputs"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                let coupling = if outputs.is_empty() {
                    "uncoupled".to_owned()
                } else if outputs.len() <= 3 {
                    format!("coupled: {}", outputs.join(", "))
                } else {
                    format!(
                        "coupled: {}, +{} more",
                        outputs[..2].join(", "),
                        outputs.len() - 2
                    )
                };
                Some(format!("{key} {} ({coupling})", fmt_signed2(val)))
            })
            .collect();
        if !affect_parts.is_empty() {
            parts.push(format!("Modeled affect: {}.", affect_parts.join("; ")));
        }
    }
    let fmt_shift_items = |items: &[(f64, &str, Value)],
                           limit: usize,
                           from_key: &str,
                           rev_key: &str|
     -> Vec<String> {
        items
            .iter()
            .take(limit)
            .filter_map(|(_, _, v)| {
                let axis = v["axis"].as_str()?;
                let from = v[from_key].as_f64()?;
                let cur = v["current"].as_f64()?;
                let delta = v["delta"].as_f64()?;
                let rev = if v[rev_key] == true {
                    ", reversed"
                } else {
                    ""
                };
                Some(format!(
                    "{axis} {} -> {} ({}{rev})",
                    fmt_signed2(from),
                    fmt_signed2(cur),
                    fmt_signed2(delta)
                ))
            })
            .collect()
    };
    if contextual && !shifts.is_empty() && !recent_shifts.is_empty() && prev_matches_baseline {
        let top = fmt_shift_items(shifts, 4, "baseline", "reversed_from_baseline");
        if !top.is_empty() {
            parts.push(format!(
                "Fresh situational shifts from baseline (and prior evaluation): {}.",
                top.join("; ")
            ));
        }
    } else {
        if !recent_shifts.is_empty() {
            let top = fmt_shift_items(recent_shifts, 3, "previous", "reversed_from_previous");
            if !top.is_empty() {
                parts.push(format!(
                    "Fresh shifts since prior evaluation: {}.",
                    top.join("; ")
                ));
            }
        }
        if !shifts.is_empty() {
            let top = fmt_shift_items(shifts, 4, "baseline", "reversed_from_baseline");
            if !top.is_empty() {
                parts.push(format!(
                    "Situational shifts from baseline: {}.",
                    top.join("; ")
                ));
            }
        } else if contextual {
            parts.push("No situational shift from baseline on current appraisal.".to_owned());
        }
    }
    if let Some(age) = appraisal_age_decisions {
        if age == 0 {
            parts.push("Appraisal freshness: fresh (current turn).".to_owned());
        } else {
            parts.push(format!(
                "Appraisal freshness: reused ({age} accepted decision{} since last appraisal).",
                if age == 1 { "" } else { "s" }
            ));
        }
    }
    parts.join(" ")
}

fn fmt_signed2(v: f64) -> String {
    let r = clean_zero((v * 100.0).round() / 100.0);
    format!("{r:+.2}")
}

fn fmt_signed3(v: f64) -> String {
    let r = clean_zero((v * 1000.0).round() / 1000.0);
    format!("{r:+.3}")
}

fn fmt_compact(v: f64) -> String {
    if v == 0.0 || v.abs() >= 0.005 {
        fmt_signed2(v)
    } else {
        fmt_signed3(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persona_model::{Appraisal, FeatureValue};

    #[test]
    fn compute_poles_never_inverts_sign_and_breaks_saturation_ties_by_preactivation() {
        // 10 axes at +0.85, warmth & detail at +0.45 (z < -1.0, yet strongly positive!).
        let skewed_positive = [
            (0.85, 1.26, "exploration"),
            (0.85, 1.26, "verification"),
            (0.85, 1.26, "clarification"),
            (0.85, 1.26, "collaboration"),
            (0.85, 1.26, "challenge"),
            (0.85, 1.26, "revision"),
            (0.85, 1.26, "integration"),
            (0.85, 1.26, "persistence"),
            (0.85, 1.26, "initiative"),
            (0.85, 1.26, "assertiveness"),
            (0.45, 0.48, "warmth"),
            (0.45, 0.48, "detail"),
        ];
        let (dom_pos, res_pos, _) = compute_poles_and_tensions(&skewed_positive, 2);
        assert!(!dom_pos.is_empty());
        assert!(
            res_pos.is_empty(),
            "strongly positive axes (+0.45) must NEVER appear in restrained_poles"
        );

        // Symmetric negative case: 10 axes at -0.85, 2 axes at -0.45.
        let skewed_negative: Vec<(f64, f64, &str)> = skewed_positive
            .iter()
            .map(|&(v, p, axis)| (-v, -p, axis))
            .collect();
        let (dom_neg, res_neg, _) = compute_poles_and_tensions(&skewed_negative, 2);
        assert!(!res_neg.is_empty());
        assert!(
            dom_neg.is_empty(),
            "strongly negative axes (-0.45) must NEVER appear in dominant_poles"
        );

        // Saturated tie-breaking: raw preactivation beats alphabetical order.
        let saturated = [
            (1.0, 20.0, "assertiveness"),
            (1.0, 28.0, "warmth"),
            (1.0, 24.0, "verification"),
            (1.0, 22.0, "detail"),
            (1.0, 21.0, "challenge"),
        ];
        let (dom_sat, _, _) = compute_poles_and_tensions(&saturated, 2);
        let ordered: Vec<&str> = dom_sat.iter().map(|p| p.axis).collect();
        assert_eq!(ordered, ["warmth", "verification", "detail", "challenge"]);
    }

    #[test]
    fn inclinations_delta_consistent_with_rounded_values_and_guards_nonfinite() {
        let contract = FeatureContract::standard();
        let mut base_outputs = BTreeMap::new();
        let mut cur_outputs = BTreeMap::new();
        for axis in &contract.outputs {
            base_outputs.insert(
                axis.id.clone(),
                Output {
                    value: 0.2004,
                    bias: 0.203,
                    direct: 0.0,
                    interaction: 0.0,
                },
            );
            cur_outputs.insert(
                axis.id.clone(),
                Output {
                    value: 0.2006,
                    bias: 0.203,
                    direct: 0.0002,
                    interaction: 0.0,
                },
            );
        }
        // Inject non-finite value on one axis to verify finiteness guard.
        cur_outputs.insert(
            "warmth".to_owned(),
            Output {
                value: f64::NAN,
                bias: f64::INFINITY,
                direct: 0.0,
                interaction: 0.0,
            },
        );
        let base_eval = Evaluation {
            model: "m".into(),
            contract: contract.digest().unwrap(),
            appraisal: Appraisal::default(),
            hidden: Vec::new(),
            outputs: base_outputs,
        };
        let cur_eval = Evaluation {
            model: "m".into(),
            contract: contract.digest().unwrap(),
            appraisal: Appraisal::default(),
            hidden: Vec::new(),
            outputs: cur_outputs,
        };

        let readings = collect_axis_readings(&contract, &base_eval, &cur_eval);
        let inclinations = build_inclinations_from_readings(&readings);

        // 0.2004 rounds to 0.200, 0.2006 rounds to 0.201 -> delta MUST be 0.001 (not omitted!).
        let exp = &inclinations["exploration"];
        assert_eq!(exp["baseline"].as_f64(), Some(0.2));
        assert_eq!(exp["value"].as_f64(), Some(0.201));
        assert_eq!(exp["delta"].as_f64(), Some(0.001));

        // Non-finite warmth safely guarded to 0.0.
        let warmth = &inclinations["warmth"];
        assert_eq!(warmth["value"].as_f64(), Some(0.0));
        assert!(warmth["delta"].as_f64().unwrap().is_finite());
    }

    #[test]
    fn tray_1_compass_includes_capped_interpretation_driven_by_and_age_while_blind_twin_strips_them() {
        let contract = FeatureContract::standard();
        let uncertainty_col = contract
            .inputs
            .iter()
            .position(|a| a.id == "uncertainty")
            .unwrap()
            * 2;
        let verification_row = contract
            .outputs
            .iter()
            .position(|a| a.id == "verification")
            .unwrap();
        let pkg = ModelPackage {
            version: 1,
            persona: "maya".into(),
            contract: contract.digest().unwrap(),
            predecessor: None,
            hidden_units: 0,
            parameters: vec![
                Parameter {
                    tensor: Tensor::Bias,
                    row: verification_row,
                    column: 0,
                    value: 0.2,
                },
                Parameter {
                    tensor: Tensor::Direct,
                    row: verification_row,
                    column: uncertainty_col,
                    value: 0.9,
                },
            ],
            intent: "verification responds to uncertainty".into(),
            evidence: Vec::new(),
        };
        let long_interp = "Observed conflicting measurements across multiple independent subsystems requiring careful verification before issuing final conclusions to peers and requester.";
        assert!(long_interp.chars().count() > MAX_COMPASS_INTERPRETATION_CHARS);
        let mut features = BTreeMap::new();
        features.insert(
            "uncertainty".to_owned(),
            FeatureValue {
                value: Some(0.8),
                evidence: vec!["experience:event-7@1".into()],
                interpretation: long_interp.to_owned(),
            },
        );
        let appraisal = Appraisal {
            features,
            reconsideration: None,
        };
        let base_eval = pkg.evaluate(&contract, &Appraisal::default()).unwrap();
        let ctx_eval = pkg.evaluate(&contract, &appraisal).unwrap();

        let tray = tray_1_compass_with_age(
            &pkg,
            &contract,
            2,
            &base_eval,
            Some(&ctx_eval),
            "current",
            &[],
            Some("object:deadbeef"),
            Some(1_700_000_000),
            Some(3),
        );
        let feat = &tray["weather"]["features"]["uncertainty"];
        let interp = feat["interpretation"]
            .as_str()
            .expect("tray_1_compass feature must include concise interpretation");
        assert!(interp.chars().count() <= MAX_COMPASS_INTERPRETATION_CHARS);
        assert!(interp.ends_with("..."));
        assert_eq!(tray["weather"]["appraisal_age_decisions"], json!(3));

        let shifts = tray["steering_profile"]["situational_shifts"]
            .as_array()
            .expect("contextual shift must be present");
        let verif_shift = shifts
            .iter()
            .find(|s| s["axis"] == "verification")
            .expect("verification shift expected");
        let drivers = verif_shift["driven_by"]
            .as_array()
            .expect("tray_1_compass shift must include driven_by");
        assert!(!drivers.is_empty());

        // Blind twin compass MUST still strip interpretation, evidence, driven_by, and identity fields.
        let blind = blind_twin_compass(&contract, &base_eval, Some(&ctx_eval), "contextual");
        let blind_feat = &blind["weather"]["features"]["uncertainty"];
        assert!(blind_feat.get("interpretation").is_none());
        assert!(blind_feat.get("evidence").is_none());
        assert!(blind.get("package").is_none());
        assert!(blind.get("wired_inputs").is_none());
        let blind_shifts = blind["steering_profile"]["situational_shifts"]
            .as_array()
            .unwrap();
        for s in blind_shifts {
            assert!(
                s.get("driven_by").is_none(),
                "blind_twin_compass must never leak driven_by weight values"
            );
        }
    }
}
