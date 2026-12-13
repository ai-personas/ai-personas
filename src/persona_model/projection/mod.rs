//! Deterministic, non-prescriptive projections of a persona's evaluated numerical
//! character state and readable named-axis parameters. Derived strictly from the
//! active feature contract, owned weights, and forward arithmetic—never from seed
//! prose, hardcoded actions, or host-selected decisions.


use super::{
    clean_zero, relu, Evaluation, FeatureContract, ForwardPass, ModelPackage, Output, Parameter,
    Result, Tensor,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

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

/// First-class, deterministic numerical character projection for reasoning.
/// Groups exact evaluated outputs by strength across symmetric bipolar bands,
/// surfaces within-persona relative contrast poles and profile tensions,
/// highlights contextual and recent shifts along with their active forward
/// terms (including hidden-unit input decomposition), and surfaces modeled VAD
/// affect with explicit network coupling metadata.
pub fn character_state(
    package: &ModelPackage,
    contract: &FeatureContract,
    current: &Evaluation,
    baseline: &Evaluation,
    contextual: bool,
) -> Result<Value> {
    character_state_with_history(package, contract, current, baseline, contextual, None, None)
}

/// Numerical character projection incorporating optional prior evaluation history
/// (for fresh `recent_shifts`) and `appraisal_age_decisions` (decisions elapsed
/// since the current contextual appraisal was recorded).
pub fn character_state_with_history(
    package: &ModelPackage,
    contract: &FeatureContract,
    current: &Evaluation,
    baseline: &Evaluation,
    contextual: bool,
    previous: Option<&Evaluation>,
    appraisal_age_decisions: Option<u64>,
) -> Result<Value> {
    character_state_with_history_impl(
        package,
        contract,
        current,
        baseline,
        contextual,
        previous,
        appraisal_age_decisions,
        Some(15),
    )
}

/// Legacy v14 character state projection retained for exact byte-level
/// verification of historical `REPLAY_PROJECTION == 14` assessments and
/// v14 decision snapshots.
pub fn character_state_with_history_v14(
    package: &ModelPackage,
    contract: &FeatureContract,
    current: &Evaluation,
    baseline: &Evaluation,
    contextual: bool,
    previous: Option<&Evaluation>,
    appraisal_age_decisions: Option<u64>,
) -> Result<Value> {
    character_state_with_history_impl(
        package,
        contract,
        current,
        baseline,
        contextual,
        previous,
        appraisal_age_decisions,
        Some(14),
    )
}

/// Legacy v13 character state projection retained for exact byte-level
/// verification of historical `REPLAY_PROJECTION` 12..=13 assessments and
/// v12..=v13 decision snapshots.
pub fn character_state_with_history_v13(
    package: &ModelPackage,
    contract: &FeatureContract,
    current: &Evaluation,
    baseline: &Evaluation,
    contextual: bool,
    previous: Option<&Evaluation>,
    appraisal_age_decisions: Option<u64>,
) -> Result<Value> {
    character_state_with_history_impl(
        package,
        contract,
        current,
        baseline,
        contextual,
        previous,
        appraisal_age_decisions,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn character_state_with_history_impl(
    package: &ModelPackage,
    contract: &FeatureContract,
    current: &Evaluation,
    baseline: &Evaluation,
    contextual: bool,
    previous: Option<&Evaluation>,
    appraisal_age_decisions: Option<u64>,
    projection_version: Option<u64>,
) -> Result<Value> {
    let expanded_poles = projection_version.is_some_and(|v| v >= 14);
    let connections = package.appraisal_connections(contract)?;

    let mut strong_positive: Vec<(f64, &str)> = Vec::new();
    let mut moderate_positive: Vec<(f64, &str)> = Vec::new();
    let mut balanced: Vec<(f64, &str)> = Vec::new();
    let mut moderate_negative: Vec<(f64, &str)> = Vec::new();
    let mut strong_negative: Vec<(f64, &str)> = Vec::new();
    let mut all_axes: Vec<(f64, &str)> = Vec::with_capacity(current.outputs.len());

    for (axis, output) in &current.outputs {
        let v = clean_zero(output.value);
        all_axes.push((v, axis.as_str()));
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

    let mut all_desc = all_axes.clone();
    all_desc.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    let mut all_asc = all_axes;
    all_asc.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(b.1)));

    let mean = if all_desc.is_empty() {
        0.0
    } else {
        all_desc.iter().map(|(v, _)| *v).sum::<f64>() / (all_desc.len() as f64)
    };

    let dominant_poles: Vec<(f64, &str)> = if expanded_poles {
        let strong: Vec<(f64, &str)> = all_desc
            .iter()
            .copied()
            .filter(|(v, _)| *v >= 0.45)
            .take(6)
            .collect();
        if strong.len() >= 3 {
            strong
        } else {
            all_desc
                .iter()
                .copied()
                .filter(|(v, _)| *v >= 0.45 || (*v >= 0.20 && (*v - mean) >= 0.35))
                .take(4)
                .collect()
        }
    } else {
        all_desc
            .iter()
            .copied()
            .filter(|(v, _)| *v >= 0.45 || (*v >= 0.20 && (*v - mean) >= 0.35))
            .take(3)
            .collect()
    };
    let dominant_set: BTreeSet<&str> = dominant_poles.iter().map(|(_, axis)| *axis).collect();

    let restrained_poles: Vec<(f64, &str)> = if expanded_poles {
        let strong: Vec<(f64, &str)> = all_asc
            .iter()
            .copied()
            .filter(|(v, axis)| !dominant_set.contains(*axis) && *v <= -0.45)
            .take(6)
            .collect();
        if strong.len() >= 3 {
            strong
        } else {
            all_asc
                .iter()
                .copied()
                .filter(|(v, axis)| {
                    !dominant_set.contains(*axis) && (*v <= -0.20 || (mean - *v) >= 0.35)
                })
                .take(4)
                .collect()
        }
    } else {
        all_asc
            .iter()
            .copied()
            .filter(|(v, axis)| {
                !dominant_set.contains(*axis) && (*v <= -0.20 || (mean - *v) >= 0.35)
            })
            .take(3)
            .collect()
    };

    let mut tensions: Vec<Value> = Vec::new();
    let max_pairs = 3.min(all_desc.len() / 2);
    for i in 0..max_pairs {
        let (top_val, top_axis) = all_desc[i];
        let (bottom_val, bottom_axis) = all_asc[i];
        let spread = top_val - bottom_val;
        if top_axis != bottom_axis && spread >= 0.60 {
            tensions.push(json!({
                "top_axis": top_axis,
                "top_value": round3(top_val),
                "bottom_axis": bottom_axis,
                "bottom_value": round3(bottom_val),
                "spread": round3(spread),
            }));
        }
    }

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
        &moderate_positive,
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
        "dominant_poles": format_band(&dominant_poles),
        "restrained_poles": format_band(&restrained_poles),
        "profile_tensions": tensions,
        "bands": {
            "strong_drives": format_band(&strong_positive),
            "moderate_leanings": format_band(&moderate_positive),
            "balanced": format_band(&balanced),
            "moderate_restraint": format_band(&moderate_negative),
            "strong_restraint": format_band(&strong_negative),
        },
    });
    if let Some(version) = projection_version {
        state["projection_version"] = json!(version);
    }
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

fn standard_output_meanings() -> &'static BTreeMap<String, String> {
    static MEANINGS: OnceLock<BTreeMap<String, String>> = OnceLock::new();
    MEANINGS.get_or_init(|| {
        FeatureContract::standard()
            .outputs
            .into_iter()
            .map(|a| (a.id, a.meaning))
            .collect()
    })
}

fn format_top_tension(state: &Value) -> Value {
    state["profile_tensions"]
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(|t| {
            let top = t["top_axis"].as_str()?;
            let bottom = t["bottom_axis"].as_str()?;
            let spread = t["spread"].as_f64().filter(|v| v.is_finite())?;
            let text = match (
                t["top_value"].as_f64().filter(|v| v.is_finite()),
                t["bottom_value"].as_f64().filter(|v| v.is_finite()),
            ) {
                (Some(tv), Some(bv)) => format!(
                    "{top} ({}) vs {bottom} ({}) (spread {spread:.2})",
                    fmt_signed2(tv),
                    fmt_signed2(bv)
                ),
                _ => format!("{top} vs {bottom} (spread {spread:.2})"),
            };
            Some(json!(text))
        })
        .unwrap_or(Value::Null)
}

fn format_modeled_affect_summary(state: &Value) -> Value {
    state["modeled_affect"]
        .as_object()
        .filter(|m| !m.is_empty())
        .map(|m| {
            let mut compact = serde_json::Map::new();
            for key in ["valence", "arousal", "dominance"] {
                if let Some(entry) = m.get(key) {
                    if let Some(val) = entry["value"].as_f64().filter(|v| v.is_finite()) {
                        let formatted = match entry.get("network_coupled").and_then(Value::as_bool)
                        {
                            Some(true) => format!("{} (coupled)", fmt_signed2(val)),
                            Some(false) => format!("{} (uncoupled)", fmt_signed2(val)),
                            None => fmt_signed2(val),
                        };
                        compact.insert(key.into(), json!(formatted));
                    }
                }
            }
            if compact.is_empty() {
                Value::Null
            } else {
                Value::Object(compact)
            }
        })
        .unwrap_or(Value::Null)
}

fn build_continuation_pull(state: &Value) -> Value {
    let Some(inclinations) = state.get("inclinations").and_then(Value::as_object) else {
        return Value::Null;
    };
    let mut values = serde_json::Map::new();
    let mut positive: Vec<(f64, &str)> = Vec::new();
    let mut negative: Vec<(f64, &str)> = Vec::new();
    for (axis, raw_val) in inclinations {
        let Some(raw) = raw_val.as_f64().filter(|v| v.is_finite()) else {
            continue;
        };
        let v = round3(raw);
        values.insert(axis.clone(), json!(v));
        if v >= 0.35 {
            positive.push((v, axis.as_str()));
        } else if v <= -0.35 {
            negative.push((v, axis.as_str()));
        }
    }
    if values.is_empty() {
        return Value::Null;
    }
    positive.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    negative.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    let strongest_positive: Vec<String> = positive
        .into_iter()
        .map(|(v, axis)| format!("{axis} {}", fmt_signed2(v)))
        .collect();
    let strongest_negative: Vec<String> = negative
        .into_iter()
        .map(|(v, axis)| format!("{axis} {}", fmt_signed2(v)))
        .collect();
    json!({
        "values": Value::Object(values),
        "strongest_positive": strongest_positive,
        "strongest_negative": strongest_negative,
    })
}

fn build_continuation_pull_v14(state: &Value) -> Value {
    const FORWARD_AXES: [&str; 5] = [
        "persistence",
        "exploration",
        "initiative",
        "challenge",
        "verification",
    ];
    let Some(inclinations) = state.get("inclinations").and_then(Value::as_object) else {
        return Value::Null;
    };
    let mut values = serde_json::Map::new();
    let mut active: Vec<(f64, &str)> = Vec::new();
    let mut restrained: Vec<(f64, &str)> = Vec::new();
    for axis in FORWARD_AXES {
        if let Some(raw) = inclinations
            .get(axis)
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
        {
            let v = round3(raw);
            values.insert(axis.into(), json!(v));
            if v >= 0.35 {
                active.push((v, axis));
            } else if v <= -0.20 {
                restrained.push((v, axis));
            }
        }
    }
    if values.is_empty() {
        return Value::Null;
    }
    active.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
    restrained.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(b.1)));
    let active_forward_drives: Vec<String> = active
        .into_iter()
        .map(|(v, axis)| format!("{axis} {}", fmt_signed2(v)))
        .collect();
    let restrained_forward_drives: Vec<String> = restrained
        .into_iter()
        .map(|(v, axis)| format!("{axis} {}", fmt_signed2(v)))
        .collect();
    json!({
        "values": Value::Object(values),
        "active_forward_drives": active_forward_drives,
        "restrained_forward_drives": restrained_forward_drives,
    })
}

/// Compact v15 character recency cue derived from a projected `character_state`
/// object, intended for placement at the tail of `snapshot.data`.
pub fn recency_cue(state: &Value) -> Value {
    recency_cue_with_continuation_pull(state, build_continuation_pull(state))
}

/// Legacy v14 compact character recency cue retained for exact verification of
/// historical `REPLAY_PROJECTION == 14` assessments and v14 decision snapshots.
pub fn recency_cue_v14(state: &Value) -> Value {
    recency_cue_with_continuation_pull(state, build_continuation_pull_v14(state))
}

fn recency_cue_with_continuation_pull(state: &Value, continuation_pull: Value) -> Value {
    let meanings = standard_output_meanings();
    let format_poles = |key: &str, limit: usize| -> Vec<Value> {
        state[key]
            .as_array()
            .into_iter()
            .flatten()
            .take(limit)
            .filter_map(|item| {
                let axis = item["axis"].as_str()?;
                let val = item["value"].as_f64().filter(|v| v.is_finite())?;
                let mut entry = json!({
                    "axis": axis,
                    "value": round3(val),
                });
                if let Some(meaning) = meanings.get(axis) {
                    entry["meaning"] = json!(meaning);
                }
                Some(entry)
            })
            .collect()
    };

    let dominant_poles = format_poles("dominant_poles", 6);
    let restrained_poles = format_poles("restrained_poles", 6);
    let top_tension = format_top_tension(state);

    let mut recent_or_situational_shifts: Vec<String> = Vec::new();
    let mut shifted_axes: BTreeSet<&str> = BTreeSet::new();
    let mut push_shifts = |key: &str, rev_key: &str, tag: &str, only_major_baseline_reversal: bool| {
        if let Some(arr) = state[key].as_array() {
            for s in arr {
                if recent_or_situational_shifts.len() >= 4 {
                    break;
                }
                let (Some(axis), Some(cur), Some(delta)) = (
                    s["axis"].as_str(),
                    s["current"].as_f64().filter(|v| v.is_finite()),
                    s["delta"].as_f64().filter(|v| v.is_finite()),
                ) else {
                    continue;
                };
                if only_major_baseline_reversal {
                    let Some(base) = s["baseline"].as_f64().filter(|v| v.is_finite()) else {
                        continue;
                    };
                    if !((base * cur) < 0.0 && round3(cur - base).abs() >= 0.25) {
                        continue;
                    }
                }
                if !shifted_axes.insert(axis) {
                    continue;
                }
                let rev = if s[rev_key] == true { ", reversed" } else { "" };
                recent_or_situational_shifts.push(format!(
                    "{axis} {} ({} vs {tag}{rev})",
                    fmt_signed2(cur),
                    fmt_signed2(delta)
                ));
            }
        }
    };
    push_shifts("situational_shifts", "reversed_from_baseline", "base", true);
    push_shifts("recent_shifts", "reversed_from_previous", "prev", false);
    push_shifts("situational_shifts", "reversed_from_baseline", "base", false);

    let modeled_affect_summary = format_modeled_affect_summary(state);

    json!({
        "basis": state.get("basis").cloned().unwrap_or(Value::Null),
        "dominant_poles": dominant_poles,
        "restrained_poles": restrained_poles,
        "continuation_pull": continuation_pull,
        "top_tension": top_tension,
        "recent_or_situational_shifts": recent_or_situational_shifts,
        "modeled_affect_summary": modeled_affect_summary,
        "appraisal_age_decisions": state
            .get("appraisal_age_decisions")
            .cloned()
            .unwrap_or(Value::Null),
    })
}

/// Legacy v13 compact character recency cue retained for exact verification of
/// historical `REPLAY_PROJECTION` 12..=13 assessments and v12..=v13 decision
/// snapshots.
pub fn recency_cue_v13(state: &Value) -> Value {
    let format_poles = |key: &str, limit: usize| -> Vec<String> {
        state[key]
            .as_array()
            .into_iter()
            .flatten()
            .take(limit)
            .filter_map(|item| {
                let axis = item["axis"].as_str()?;
                let val = item["value"].as_f64().filter(|v| v.is_finite())?;
                Some(format!("{axis} {}", fmt_signed2(val)))
            })
            .collect()
    };

    let dominant_poles = format_poles("dominant_poles", 3);
    let restrained_poles = format_poles("restrained_poles", 3);
    let top_tension = format_top_tension(state);

    let mut recent_or_situational_shifts: Vec<String> = Vec::new();
    let mut shifted_axes: BTreeSet<&str> = BTreeSet::new();
    let mut push_shifts = |key: &str, rev_key: &str, tag: &str| {
        if let Some(arr) = state[key].as_array() {
            for s in arr {
                if recent_or_situational_shifts.len() >= 3 {
                    break;
                }
                let (Some(axis), Some(cur), Some(delta)) = (
                    s["axis"].as_str(),
                    s["current"].as_f64().filter(|v| v.is_finite()),
                    s["delta"].as_f64().filter(|v| v.is_finite()),
                ) else {
                    continue;
                };
                if !shifted_axes.insert(axis) {
                    continue;
                }
                let rev = if s[rev_key] == true { ", reversed" } else { "" };
                recent_or_situational_shifts.push(format!(
                    "{axis} {} ({} vs {tag}{rev})",
                    fmt_signed2(cur),
                    fmt_signed2(delta)
                ));
            }
        }
    };
    push_shifts("recent_shifts", "reversed_from_previous", "prev");
    push_shifts("situational_shifts", "reversed_from_baseline", "base");

    let modeled_affect_summary = format_modeled_affect_summary(state);

    json!({
        "basis": state.get("basis").cloned().unwrap_or(Value::Null),
        "dominant_poles": dominant_poles,
        "restrained_poles": restrained_poles,
        "top_tension": top_tension,
        "recent_or_situational_shifts": recent_or_situational_shifts,
        "modeled_affect_summary": modeled_affect_summary,
        "appraisal_age_decisions": state
            .get("appraisal_age_decisions")
            .cloned()
            .unwrap_or(Value::Null),
    })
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
    dominant: &[(f64, &str)],
    restrained: &[(f64, &str)],
    moderate: &[(f64, &str)],
    tensions: &[Value],
    affect: &serde_json::Map<String, Value>,
    shifts: &[(f64, &str, Value)],
    recent_shifts: &[(f64, &str, Value)],
    prev_matches_baseline: bool,
    appraisal_age_decisions: Option<u64>,
) -> String {
    let fmt_list = |items: &[(f64, &str)]| -> String {
        items
            .iter()
            .map(|(v, axis)| format!("{axis} ({})", fmt_signed2(*v)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut parts = Vec::new();
    parts.push(if contextual {
        "Active contextual character state:".to_owned()
    } else {
        "Active baseline character state (all situational inputs currently unknown):".to_owned()
    });
    if !dominant.is_empty() {
        parts.push(format!("Dominant poles: {}.", fmt_list(dominant)));
    } else if !moderate.is_empty() {
        let cap = moderate.len().min(3);
        parts.push(format!("Moderate leanings: {}.", fmt_list(&moderate[..cap])));
    }
    if !restrained.is_empty() {
        let all_relative = restrained.iter().all(|(v, _)| *v > -0.20);
        if all_relative {
            parts.push(format!(
                "Relatively restrained poles: {}.",
                fmt_list(restrained)
            ));
        } else {
            let formatted = restrained
                .iter()
                .map(|(v, axis)| {
                    if *v <= -0.20 {
                        format!("{axis} ({})", fmt_signed2(*v))
                    } else {
                        format!("{axis} ({}, relative low)", fmt_signed2(*v))
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            parts.push(format!("Restrained poles: {formatted}."));
        }
    }
    if dominant.is_empty() && moderate.is_empty() && restrained.is_empty() {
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

fn round3(v: f64) -> f64 {
    clean_zero((v * 1000.0).round() / 1000.0)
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
