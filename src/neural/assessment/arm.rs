//! The only varying data in a matched request. Evaluate each owned package on
//! the same appraisals unless the owner explicitly chose its historical baseline
//! as the common-response control. Always projects via `blind_twin_compass` so
//! `package`, `weight_digest`, `epoch`, `wired_inputs`, and evidence handles
//! never leak into blind twin arms.
use crate::neural::{failure, Result};
use crate::persona_model::{Appraisal, Evaluation, FeatureContract, ModelPackage};
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::neural) enum Condition {
    Active,
    Candidate,
    Omitted,
    Contextual,
    OwnBaseline,
}

impl Condition {
    pub(in crate::neural) fn name(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Candidate => "candidate",
            Self::Omitted => "no_character",
            Self::Contextual => "contextual",
            Self::OwnBaseline => "own_baseline",
        }
    }

    pub(in crate::neural) fn package<'a, T>(
        self,
        active: &'a T,
        candidate: Option<&'a T>,
    ) -> Result<Option<&'a T>> {
        match self {
            Self::Omitted => Ok(None),
            Self::Candidate => candidate
                .map(Some)
                .ok_or_else(|| failure("Missing comparison candidate")),
            _ => Ok(Some(active)),
        }
    }
}

pub(in crate::neural) struct Numerics {
    pub(in crate::neural) evaluation: Option<Evaluation>,
    pub(in crate::neural) compass: Option<Value>,
    pub(in crate::neural) option_inclinations: Option<Value>,
}

fn compass_has_leaked_fields(compass: &Value) -> bool {
    let Some(obj) = compass.as_object() else {
        return true;
    };
    if obj.contains_key("package")
        || obj.contains_key("weight_digest")
        || obj.contains_key("epoch")
        || obj.contains_key("wired_inputs")
    {
        return true;
    }
    if let Some(features) = compass["weather"]["features"].as_object() {
        for feat in features.values() {
            if feat.get("evidence").is_some() || feat.get("interpretation").is_some() {
                return true;
            }
        }
    }
    false
}

impl Numerics {
    pub(super) fn evaluate(
        condition: Condition,
        contract: &FeatureContract,
        package: Option<&ModelPackage>,
        common: &Appraisal,
    ) -> Result<Self> {
        if (condition == Condition::Omitted) != package.is_none() {
            return Err(failure("Numerical comparison arm and package differ"));
        }
        let Some(p) = package else {
            return Ok(Self {
                evaluation: None,
                compass: None,
                option_inclinations: None,
            });
        };
        let baseline = Appraisal::default();
        let baseline_eval = p.evaluate(contract, &baseline).map_err(failure)?;
        let effective = if condition == Condition::OwnBaseline {
            &baseline
        } else {
            common
        };
        let contextual = effective.features.values().any(|f| f.value.is_some());
        let evaluation = if effective == &baseline {
            baseline_eval.clone()
        } else {
            p.evaluate(contract, effective).map_err(failure)?
        };
        let weather_status = if contextual { "contextual" } else { "baseline" };
        let compass = crate::persona_model::projection::blind_twin_compass(
            contract,
            &baseline_eval,
            contextual.then_some(&evaluation),
            weather_status,
        );
        Ok(Self {
            evaluation: Some(evaluation),
            compass: Some(compass),
            option_inclinations: None,
        })
    }

    pub(in crate::neural) fn data(&self, fixed: &Value) -> Value {
        let mut data = fixed.clone();
        if let Some(compass) = &self.compass {
            data["compass"] = compass.clone();
        }
        if let Some(e) = &self.evaluation {
            data["character"] = json!(e.inclinations());
        }
        if let Some(values) = &self.option_inclinations {
            data["option_inclinations"] = values.clone();
        }
        data
    }

    /// Check the retained data and assessment summary, including *absence*,
    /// not merely agreement between the two recorded copies of a wrong vector.
    pub(super) fn verify(
        &self,
        model: &Value,
        input: &Value,
        arm: &Value,
        projection: u64,
    ) -> Result<()> {
        if input.get("unblinding").is_some() || input.get("blind_label").is_some() {
            return Err(failure(
                "Blind comparison arm input must not carry unblinding metadata or arm labels",
            ));
        }
        if let Some(e) = &self.evaluation {
            if *model != e.model
                || arm["evaluation"] != json!(e)
                || input["character"] != json!(e.inclinations())
            {
                return Err(failure(
                    "Recorded behavior comparison differs from the numerical evaluation actually supplied",
                ));
            }
        } else if input.get("character").is_some()
            || input.get("compass").is_some()
            || input.get("character_state").is_some()
            || input.get("active_character_cue").is_some()
            || !arm["evaluation"].is_null()
        {
            return Err(failure(
                "Omitted-character arm contains a numerical evaluation",
            ));
        }
        if projection >= 18 {
            if input.get("compass") != self.compass.as_ref() {
                return Err(failure(
                    "Recorded behavior comparison differs from the blinded twin compass projection",
                ));
            }
            if let Some(compass) = input.get("compass") {
                if compass_has_leaked_fields(compass) {
                    return Err(failure(
                        "Blind comparison arm compass leaks package, weight_digest, epoch, wired_inputs, or evidence",
                    ));
                }
            }
        } else if let (Some(expected), Some(actual)) = (self.compass.as_ref(), input.get("compass"))
        {
            // Historical pre-v18 assessments may have serialized `tray_1_compass`
            // with matching `basis` and `inclinations`.
            if actual != expected
                && (actual["basis"] != expected["basis"]
                    || actual["inclinations"] != expected["inclinations"])
            {
                return Err(failure(
                    "Recorded behavior comparison differs from the canonical compass projection",
                ));
            }
        }
        if projection >= 18
            && (input.get("option_inclinations").is_some()
                || arm.get("option_inclinations").is_some())
        {
            return Err(failure(
                "Unexpected option_inclinations on blind comparison arm",
            ));
        }
        Ok(())
    }
}
