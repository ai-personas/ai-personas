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
        })
    }

    pub(in crate::neural) fn data(&self, fixed: &Value) -> Value {
        let mut data = fixed.clone();
        if let Some(compass) = &self.compass {
            data["compass"] = compass.clone();
        }
        data
    }

    /// Check the retained data and assessment summary, including *absence*,
    /// not merely agreement between the two recorded copies of a wrong vector.
    pub(super) fn verify(&self, model: &Value, input: &Value, arm: &Value) -> Result<()> {
        if input.get("unblinding").is_some()
            || input.get("blind_label").is_some()
            || input.get("character").is_some()
        {
            return Err(failure(
                "Blind comparison arm input must not carry unblinding metadata, arm labels, or unblinded character duplicates",
            ));
        }
        if let Some(e) = &self.evaluation {
            if *model != e.model || arm["evaluation"] != json!(e) {
                return Err(failure(
                    "Recorded behavior comparison differs from the numerical evaluation actually supplied",
                ));
            }
        } else if input.get("compass").is_some() || !arm["evaluation"].is_null() {
            return Err(failure(
                "Omitted-character arm contains a numerical evaluation",
            ));
        }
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
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persona_model::{FeatureValue, Parameter, Tensor};
    use std::collections::BTreeMap;

    fn sample_package(bias: f64, direct_uncertainty: f64) -> ModelPackage {
        let mut pkg = ModelPackage {
            version: 1,
            persona: "maya".to_owned(),
            contract: FeatureContract::standard_digest().to_owned(),
            predecessor: None,
            hidden_units: 0,
            parameters: vec![
                Parameter {
                    tensor: Tensor::Bias,
                    row: 0,
                    column: 0,
                    value: bias,
                },
                Parameter {
                    tensor: Tensor::Direct,
                    row: 0,
                    column: 0,
                    value: direct_uncertainty,
                },
            ],
            intent: "unit test package".to_owned(),
            evidence: vec!["experience:event-1@1".to_owned()],
        };
        pkg.canonicalize();
        pkg
    }

    fn contextual_appraisal() -> Appraisal {
        let mut features = BTreeMap::new();
        features.insert(
            "uncertainty".to_owned(),
            FeatureValue {
                value: Some(0.8),
                evidence: vec!["experience:event-7@1".to_owned()],
                interpretation: "Requirements remain ambiguous".to_owned(),
            },
        );
        Appraisal {
            features,
            reconsideration: None,
        }
    }

    #[test]
    fn numerics_evaluate_and_verify_strip_identifying_fields_and_reject_leaks() {
        let contract = FeatureContract::standard_ref();
        let pkg = sample_package(0.25, 0.5);
        let model_digest = pkg.digest().expect("model digest");
        let appraisal = contextual_appraisal();

        let nums = Numerics::evaluate(Condition::Active, contract, Some(&pkg), &appraisal)
            .expect("evaluate active");
        let compass = nums.compass.as_ref().expect("active compass present");
        assert!(!compass_has_leaked_fields(compass));
        assert!(compass.get("package").is_none());
        assert!(compass.get("weight_digest").is_none());
        assert!(compass.get("epoch").is_none());
        assert!(compass.get("wired_inputs").is_none());
        assert!(compass["weather"]["features"]["uncertainty"]
            .get("evidence")
            .is_none());
        assert!(compass["weather"]["features"]["uncertainty"]
            .get("interpretation")
            .is_none());

        let fixed = json!({"situation": "hello", "resources": [], "output_meanings": contract.outputs});
        let input_data = nums.data(&fixed);
        let arm_record = json!({ "evaluation": nums.evaluation });
        nums.verify(&json!(model_digest), &input_data, &arm_record)
            .expect("clean active arm verifies");

        // Reject unblinding/blind_label/character metadata on arm input.
        for forbidden in ["unblinding", "blind_label", "character"] {
            let mut bad_input = input_data.clone();
            bad_input[forbidden] = json!("leaked");
            assert!(nums
                .verify(&json!(model_digest), &bad_input, &arm_record)
                .is_err());
        }

        // OwnBaseline evaluates Appraisal::default() even when given a contextual appraisal.
        let own_base = Numerics::evaluate(Condition::OwnBaseline, contract, Some(&pkg), &appraisal)
            .expect("evaluate own_baseline");
        assert_eq!(
            own_base.evaluation.as_ref().expect("eval").appraisal,
            Appraisal::default()
        );
        assert_ne!(own_base.compass, nums.compass);

        // Omitted condition must have no package, no compass, and null evaluation.
        assert!(Numerics::evaluate(Condition::Omitted, contract, Some(&pkg), &appraisal).is_err());
        let omitted = Numerics::evaluate(Condition::Omitted, contract, None, &appraisal)
            .expect("evaluate omitted");
        assert!(omitted.compass.is_none());
        assert!(omitted.evaluation.is_none());
        let omitted_data = omitted.data(&fixed);
        omitted
            .verify(&Value::Null, &omitted_data, &json!({ "evaluation": null }))
            .expect("clean omitted arm verifies");
        let mut leaked_omitted = omitted_data.clone();
        leaked_omitted["compass"] = compass.clone();
        assert!(omitted
            .verify(&Value::Null, &leaked_omitted, &json!({ "evaluation": null }))
            .is_err());

        // compass_has_leaked_fields detects every forbidden field.
        for leak_key in ["package", "weight_digest", "epoch", "wired_inputs"] {
            let mut bad = compass.clone();
            bad[leak_key] = json!("secret");
            assert!(compass_has_leaked_fields(&bad));
        }
        let mut bad_feat = compass.clone();
        bad_feat["weather"]["features"]["uncertainty"]["evidence"] =
            json!(["experience:event-7@1"]);
        assert!(compass_has_leaked_fields(&bad_feat));
    }
}
