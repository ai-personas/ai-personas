//! The only varying data in a matched request. Evaluate each owned package on
//! the same appraisals unless the owner explicitly chose its historical baseline
//! as the common-response control. Option appraisals stay fixed even then.
use super::paused::Route;
use crate::neural::{failure, Result};
use crate::persona_model::{Appraisal, Evaluation, FeatureContract, ModelPackage};
use serde_json::{json, Value};

#[derive(Clone, Copy, PartialEq, Eq)]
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
    pub(in crate::neural) character_state: Option<Value>,
    pub(in crate::neural) active_character_cue: Option<Value>,
    pub(in crate::neural) option_inclinations: Option<Value>,
}

impl Numerics {
    pub(super) fn evaluate(
        condition: Condition,
        contract: &FeatureContract,
        package: Option<&ModelPackage>,
        common: &Appraisal,
        routes: &[Route],
        projection: u64,
        reappraised: bool,
    ) -> Result<Self> {
        if (condition == Condition::Omitted) != package.is_none() {
            return Err(failure("Numerical comparison arm and package differ"));
        }
        let Some(p) = package else {
            return Ok(Self {
                evaluation: None,
                character_state: None,
                active_character_cue: None,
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
        let contextual = effective
            .features
            .values()
            .any(|f| f.value.is_some());
        let evaluation = if projection >= 12 {
            if effective == &baseline {
                baseline_eval.clone()
            } else {
                p.evaluate(contract, effective).map_err(failure)?
            }
        } else if contextual {
            p.evaluate(contract, effective).map_err(failure)?
        } else {
            baseline_eval.clone()
        };
        let (character_state, active_character_cue) = if projection >= 12 {
            let mut state = if projection >= 15 {
                crate::persona_model::projection::character_state_with_history(
                    p,
                    contract,
                    &evaluation,
                    &baseline_eval,
                    contextual,
                    None,
                    None,
                )
            } else if projection == 14 {
                crate::persona_model::projection::character_state_with_history_v14(
                    p,
                    contract,
                    &evaluation,
                    &baseline_eval,
                    contextual,
                    None,
                    None,
                )
            } else {
                crate::persona_model::projection::character_state_with_history_v13(
                    p,
                    contract,
                    &evaluation,
                    &baseline_eval,
                    contextual,
                    None,
                    None,
                )
            }
            .map_err(failure)?;
            // A retrospective reappraisal's prose interpretation belongs to the
            // authorizing probe, never to the isolated counterfactual arms.
            if reappraised {
                if let Some(affect) = state
                    .get_mut("modeled_affect")
                    .and_then(Value::as_object_mut)
                {
                    for entry in affect.values_mut() {
                        if let Some(obj) = entry.as_object_mut() {
                            obj.remove("interpretation");
                        }
                    }
                }
            }
            let cue = crate::persona_model::projection::recency_cue(&state);
            (Some(state), Some(cue))
        } else {
            (None, None)
        };
        let mut conditional = Vec::new();
        for r in routes {
            let e = p.evaluate(contract, &r.appraisal).map_err(failure)?;
            conditional.push(json!({"option":r.option,"inclinations":e.inclinations()}));
        }
        Ok(Self {
            evaluation: Some(evaluation),
            character_state,
            active_character_cue,
            option_inclinations: (!conditional.is_empty()).then_some(Value::Array(conditional)),
        })
    }

    pub(in crate::neural) fn data(&self, fixed: &Value) -> Value {
        let mut data = fixed.clone();
        if let Some(state) = &self.character_state {
            data["character_state"] = state.clone();
        }
        if let Some(e) = &self.evaluation {
            data["character"] = json!(e.inclinations());
        }
        if let Some(values) = &self.option_inclinations {
            data["option_inclinations"] = values.clone();
        }
        if let Some(cue) = &self.active_character_cue {
            data["active_character_cue"] = cue.clone();
        }
        data
    }

    /// Check the retained data and assessment summary, including *absence*,
    /// not merely agreement between the two recorded copies of a wrong vector.
    pub(super) fn verify(&self, model: &Value, input: &Value, arm: &Value) -> Result<()> {
        if let Some(e) = &self.evaluation {
            if *model != e.model
                || arm["evaluation"] != json!(e)
                || input["character"] != json!(e.inclinations())
            {
                return Err(failure("Recorded behavior comparison differs from the numerical evaluation actually supplied"));
            }
        } else if input.get("character").is_some()
            || input.get("character_state").is_some()
            || input.get("active_character_cue").is_some()
            || !arm["evaluation"].is_null()
        {
            return Err(failure(
                "Omitted-character arm contains a numerical evaluation",
            ));
        }
        if input.get("character_state") != self.character_state.as_ref() {
            return Err(failure(
                "Recorded behavior comparison differs from the projected character state",
            ));
        }
        if input.get("active_character_cue") != self.active_character_cue.as_ref() {
            return Err(failure(
                "Recorded behavior comparison differs from the projected active character cue",
            ));
        }
        if input.get("option_inclinations") != self.option_inclinations.as_ref()
            || arm.get("option_inclinations") != self.option_inclinations.as_ref()
        {
            return Err(failure("Conditional inclinations differ from the owned package and frozen option appraisals"));
        }
        Ok(())
    }
}
