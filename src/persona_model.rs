//! Directly authored character parameters. Forward arithmetic only: no fitting,
//! gradients, optimizer, automatic parameter search, or implicit weight update.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

mod paths;
pub mod projection;
pub use paths::OutputPaths;

pub type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Axis {
    pub id: String,
    /// Shared interface meaning, not a persona-specific instruction.
    pub meaning: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FeatureContract {
    pub version: u32,
    pub inputs: Vec<Axis>,
    pub outputs: Vec<Axis>,
}

static STANDARD_FEATURE_CONTRACT: std::sync::OnceLock<(FeatureContract, String)> =
    std::sync::OnceLock::new();

impl FeatureContract {
    fn standard_cached() -> &'static (Self, String) {
        STANDARD_FEATURE_CONTRACT.get_or_init(|| {
            let c = Self::build_standard();
            let d = digest(&c).expect("standard FeatureContract digest");
            (c, d)
        })
    }

    pub fn standard_ref() -> &'static Self {
        &Self::standard_cached().0
    }

    pub fn standard_digest() -> &'static str {
        &Self::standard_cached().1
    }

    pub fn standard() -> Self {
        Self::standard_ref().clone()
    }

    fn build_standard() -> Self {
        let inputs = [
            (
                "uncertainty",
                "Uncertainty about facts relevant to the current choice",
            ),
            (
                "ambiguity",
                "Unspecified intent or requirements relevant to this choice",
            ),
            ("novelty", "Unfamiliarity of this situation"),
            (
                "evidence_conflict",
                "Conflict among relevant observations or claims",
            ),
            (
                "consequence",
                "Magnitude of consequences of an incorrect choice",
            ),
            ("reversibility", "Ease of reversing the contemplated action"),
            ("urgency", "Evidence of actual time pressure"),
            (
                "peer_relevance",
                "Evidence that an available peer could help",
            ),
            (
                "obligation_gap",
                "Extent of outstanding accepted responsibility",
            ),
            (
                "feasible_work",
                "Useful remaining work possible with current resources",
            ),
            ("progress", "Observed advance toward the intended result"),
            (
                "repetition",
                "Repeated activity without new relevant evidence or improvement",
            ),
            (
                "integration_gap",
                "Extent to which useful parts have yet to form the intended result",
            ),
            (
                "social_opportunity",
                "Opportunity for a meaningful social exchange",
            ),
            (
                "criticism",
                "Relevant criticism or contrary perspective received",
            ),
            (
                "valence",
                "Current modeled affect: unpleasant (-1) to pleasant (+1)",
            ),
            (
                "arousal",
                "Current modeled affect: low (-1) to high (+1) activation",
            ),
            (
                "dominance",
                "Current modeled affect: low (-1) to high (+1) sense of control",
            ),
        ];
        let outputs = [
            (
                "exploration",
                "Inclination to explore alternatives and unfamiliar approaches",
            ),
            (
                "verification",
                "Inclination to seek discriminating checks and evidence",
            ),
            (
                "clarification",
                "Inclination to clarify relevant uncertainty with others",
            ),
            (
                "collaboration",
                "Inclination to seek or offer a useful contribution",
            ),
            ("challenge", "Inclination to question a claim or agreement"),
            (
                "revision",
                "Willingness to revise an interpretation or approach",
            ),
            (
                "integration",
                "Attention to how contributions form a useful whole",
            ),
            (
                "persistence",
                "Inclination to pursue further purposeful effort",
            ),
            (
                "initiative",
                "Inclination to originate useful work or interaction",
            ),
            (
                "warmth",
                "Warmth and interpersonal consideration in communication",
            ),
            (
                "assertiveness",
                "Directness and willingness to state a position",
            ),
            ("detail", "Preference for elaboration rather than brevity"),
        ];
        let axes = |items: &[(&str, &str)]| {
            items
                .iter()
                .map(|(id, meaning)| Axis {
                    id: (*id).into(),
                    meaning: (*meaning).into(),
                })
                .collect()
        };
        Self {
            version: 1,
            inputs: axes(&inputs),
            outputs: axes(&outputs),
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.version != 1 || self.inputs.is_empty() || self.outputs.is_empty() {
            return Err("feature contract needs version 1 and nonempty inputs and outputs".into());
        }
        for axes in [&self.inputs, &self.outputs] {
            let mut ids = BTreeSet::new();
            for axis in axes {
                if axis.id.is_empty()
                    || axis.id.chars().any(char::is_whitespace)
                    || axis.meaning.trim().is_empty()
                    || !ids.insert(&axis.id)
                {
                    return Err(format!("invalid or duplicate feature axis {}", axis.id));
                }
            }
        }
        Ok(())
    }

    pub fn digest(&self) -> Result<String> {
        if self == Self::standard_ref() {
            return Ok(Self::standard_digest().to_owned());
        }
        digest(self)
    }
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Tensor {
    Bias,
    Direct,
    Hidden,
    HiddenBias,
    Output,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Parameter {
    pub tensor: Tensor,
    pub row: usize,
    /// Bias tensors use column zero. Input columns are [value, known] per input axis.
    pub column: usize,
    pub value: f64,
}

/// Sparse representation: every unspecified coordinate is exactly zero.
/// No random values or learned defaults are supplied by the host.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ModelPackage {
    pub version: u32,
    pub persona: String,
    pub contract: String,
    pub predecessor: Option<String>,
    pub hidden_units: usize,
    #[serde(default)]
    pub parameters: Vec<Parameter>,
    pub intent: String,
    pub evidence: Vec<String>,
}

pub const MAX_HIDDEN_UNITS: usize = 64;
pub const MAX_WEIGHT: f64 = 32.0;

impl ModelPackage {
    pub fn validate(&self, contract: &FeatureContract) -> Result<()> {
        contract.validate()?;
        if self.version != 1
            || self.persona.trim().is_empty()
            || self.intent.trim().is_empty()
            || self.predecessor.as_ref().is_some_and(|p| p.trim().is_empty())
            || self.contract != contract.digest()?
        {
            return Err("invalid model version, owner, intent or feature-contract binding".into());
        }
        if self.hidden_units > MAX_HIDDEN_UNITS {
            return Err(format!(
                "hidden_units ({}) exceeds maximum allowed ({MAX_HIDDEN_UNITS})",
                self.hidden_units
            ));
        }
        let mut seen = BTreeSet::new();
        for p in &self.parameters {
            self.check_coordinate(contract, p.tensor, p.row, p.column)?;
            if !p.value.is_finite() || !seen.insert((p.tensor, p.row, p.column)) {
                return Err("nonfinite or duplicate model parameter".into());
            }
            if p.value.abs() > MAX_WEIGHT {
                return Err(format!(
                    "parameter {:?}[{},{}] magnitude {} exceeds maximum allowed ({MAX_WEIGHT})",
                    p.tensor, p.row, p.column, p.value
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn check_coordinate(
        &self,
        contract: &FeatureContract,
        tensor: Tensor,
        row: usize,
        column: usize,
    ) -> Result<()> {
        let inputs = contract
            .inputs
            .len()
            .checked_mul(2)
            .ok_or("input dimension overflow")?;
        let shape = match tensor {
            Tensor::Bias => (contract.outputs.len(), 1),
            Tensor::Direct => (contract.outputs.len(), inputs),
            Tensor::Hidden => (self.hidden_units, inputs),
            Tensor::HiddenBias => (self.hidden_units, 1),
            Tensor::Output => (contract.outputs.len(), self.hidden_units),
        };
        if row >= shape.0 || column >= shape.1 {
            return Err(format!(
                "parameter {tensor:?}[{row},{column}] outside {shape:?}"
            ));
        }
        Ok(())
    }

    pub fn canonicalize(&mut self) {
        self.parameters.retain(|p| p.value != 0.0);
        self.parameters.sort_by_key(|p| (p.tensor, p.row, p.column));
    }

    pub fn digest(&self) -> Result<String> {
        if self.parameters.iter().any(|p| !p.value.is_finite()) {
            return Err("nonfinite model parameter cannot be hashed".into());
        }
        let mut canonical = self.clone();
        canonical.canonicalize();
        digest(&canonical)
    }

    /// Exact closed-form liveness check for each hidden unit across all valid
    /// appraisals (`value in [-1, 1], known in {0, 1}`, with `value = 0` when
    /// `known = 0`). A hidden unit with maximum achievable preactivation <= 0
    /// is globally dead (`ReLU(z) == 0` for every valid appraisal).
    fn live_hidden_units(&self, contract: &FeatureContract) -> Vec<bool> {
        if self.hidden_units == 0 {
            return Vec::new();
        }
        let num_inputs = contract.inputs.len();
        let mut biases = vec![0.0_f64; self.hidden_units];
        let mut val_weights = vec![vec![0.0_f64; num_inputs]; self.hidden_units];
        let mut known_weights = vec![vec![0.0_f64; num_inputs]; self.hidden_units];
        for p in &self.parameters {
            if p.value == 0.0 {
                continue;
            }
            match p.tensor {
                Tensor::HiddenBias => biases[p.row] += p.value,
                Tensor::Hidden => {
                    let axis_idx = p.column / 2;
                    if p.column.is_multiple_of(2) {
                        val_weights[p.row][axis_idx] = p.value;
                    } else {
                        known_weights[p.row][axis_idx] = p.value;
                    }
                }
                _ => {}
            }
        }
        (0..self.hidden_units)
            .map(|unit| {
                let mut max_pre = biases[unit];
                for (&val_w, &known_w) in val_weights[unit].iter().zip(&known_weights[unit]) {
                    let axis_max = val_w.abs() + known_w;
                    if axis_max > 0.0 {
                        max_pre += axis_max;
                    }
                }
                max_pre > 0.0
            })
            .collect()
    }

    /// Identity of the response function's representation, shared across
    /// owners when their contract, effective shape and coordinate values are
    /// identical. Unreachable or globally dead zero-effect hidden units are
    /// excluded so topology padding cannot forge a numerical change.
    /// It never grants ownership or replaces the immutable package identity.
    pub fn numerical_digest(&self, contract: &FeatureContract) -> Result<String> {
        self.validate(contract)?;
        let live_units = self.live_hidden_units(contract);
        let mut has_output = vec![false; self.hidden_units];
        for p in &self.parameters {
            if p.tensor == Tensor::Output && p.value != 0.0 {
                has_output[p.column] = true;
            }
        }
        let mut remap: BTreeMap<usize, usize> = BTreeMap::new();
        for (unit, (&out_connected, &is_live)) in has_output.iter().zip(&live_units).enumerate() {
            if out_connected && is_live {
                let new_idx = remap.len();
                remap.insert(unit, new_idx);
            }
        }
        let effective_hidden_units = remap.len();
        let mut coordinates: Vec<_> = self
            .parameters
            .iter()
            .filter(|p| p.value != 0.0)
            .filter_map(|p| {
                let (row, column) = match p.tensor {
                    Tensor::Bias | Tensor::Direct => (p.row, p.column),
                    Tensor::Hidden | Tensor::HiddenBias => (*remap.get(&p.row)?, p.column),
                    Tensor::Output => (p.row, *remap.get(&p.column)?),
                };
                Some((p.tensor, row, column, clean_zero(p.value).to_bits()))
            })
            .collect();
        coordinates.sort_unstable();
        digest(&(
            "persona-numerics-v1",
            &self.contract,
            effective_hidden_units,
            coordinates,
        ))
    }

    /// Nonzero parameter paths from appraisal value or known-mask columns to
    /// output axes through live units. Globally dead hidden units are excluded.
    pub fn appraisal_connections(
        &self,
        contract: &FeatureContract,
    ) -> Result<BTreeMap<String, BTreeSet<String>>> {
        self.validate(contract)?;
        let live_units = self.live_hidden_units(contract);
        let mut hidden_outputs: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
        for p in self
            .parameters
            .iter()
            .filter(|p| p.tensor == Tensor::Output && p.value != 0.0)
        {
            if live_units[p.column] {
                hidden_outputs.entry(p.column).or_default().insert(p.row);
            }
        }
        let mut connections: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for p in self.parameters.iter().filter(|p| p.value != 0.0) {
            let mut connect = |output: usize| {
                connections
                    .entry(contract.inputs[p.column / 2].id.clone())
                    .or_default()
                    .insert(contract.outputs[output].id.clone());
            };
            match p.tensor {
                Tensor::Direct => connect(p.row),
                Tensor::Hidden => {
                    if let Some(rows) = hidden_outputs.get(&p.row) {
                        for row in rows {
                            connect(*row);
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(connections)
    }

    fn forward(
        &self,
        contract: &FeatureContract,
        appraisal: &Appraisal,
    ) -> Result<ForwardPass> {
        self.validate(contract)?;
        appraisal.validate(contract)?;
        let mut input = Vec::with_capacity(contract.inputs.len() * 2);
        for axis in &contract.inputs {
            match appraisal.features.get(&axis.id).and_then(|f| f.value) {
                Some(value) => input.extend([clean_zero(value), 1.0]),
                None => input.extend([0.0, 0.0]),
            }
        }
        let mut hidden = Vec::new();
        hidden
            .try_reserve_exact(self.hidden_units)
            .map_err(|e| format!("host allocation failure: {e}"))?;
        hidden.resize(self.hidden_units, 0.0);
        let mut direct = vec![0.0; contract.outputs.len()];
        let mut bias = vec![0.0; contract.outputs.len()];
        // Accumulate in the same order for equivalent sparse encodings.
        let mut parameters: Vec<_> = self.parameters.iter().filter(|p| p.value != 0.0).collect();
        parameters.sort_by_key(|p| (p.tensor, p.row, p.column));
        for p in &parameters {
            match p.tensor {
                Tensor::Bias => bias[p.row] = p.value,
                Tensor::Direct => direct[p.row] += p.value * input[p.column],
                Tensor::Hidden => hidden[p.row] += p.value * input[p.column],
                Tensor::HiddenBias => hidden[p.row] += p.value,
                Tensor::Output => {}
            }
        }
        if hidden.iter().chain(&direct).any(|v| !v.is_finite()) {
            return Err(
                "forward arithmetic overflow; no output or parameter update adopted".into(),
            );
        }
        let mut interaction = vec![0.0; contract.outputs.len()];
        for p in parameters {
            if p.tensor == Tensor::Output {
                interaction[p.row] += p.value * relu(hidden[p.column]);
            }
        }
        let mut outputs = BTreeMap::new();
        for (i, axis) in contract.outputs.iter().enumerate() {
            let b = clean_zero(bias[i]);
            let d = clean_zero(direct[i]);
            let inter = clean_zero(interaction[i]);
            let preactivation = clean_zero(b + d + inter);
            if !preactivation.is_finite() {
                return Err("forward output overflow".into());
            }
            outputs.insert(
                axis.id.clone(),
                Output {
                    value: clean_zero(preactivation.tanh()),
                    bias: b,
                    direct: d,
                    interaction: inter,
                },
            );
        }
        for sum in &mut hidden {
            *sum = clean_zero(*sum);
        }
        Ok(ForwardPass { input, hidden_sums: hidden, outputs })
    }

    pub fn evaluate(
        &self,
        contract: &FeatureContract,
        appraisal: &Appraisal,
    ) -> Result<Evaluation> {
        let ForwardPass { mut hidden_sums, outputs, .. } = self.forward(contract, appraisal)?;
        for sum in &mut hidden_sums {
            *sum = relu(*sum);
        }
        let mut normalized_appraisal = appraisal.clone();
        for feature in normalized_appraisal.features.values_mut() {
            if let Some(value) = &mut feature.value {
                *value = clean_zero(*value);
            }
        }
        Ok(Evaluation {
            model: self.digest()?,
            contract: self.contract.clone(),
            appraisal: normalized_appraisal,
            hidden: hidden_sums,
            outputs,
        })
    }

    pub fn patch(&self, contract: &FeatureContract, patch: &ParameterPatch) -> Result<Self> {
        self.validate(contract)?;
        let current = self.digest()?;
        let expected_raw = patch.expected_model.trim();
        let expected_model = expected_raw.strip_prefix("object:").unwrap_or(expected_raw);
        if expected_model != current
            || patch.reason.trim().is_empty()
            || patch.edits.is_empty()
        {
            return Err("patch requires the exact predecessor, reason and literal edits".into());
        }
        let mut candidate = self.clone();
        if let Some(units) = patch.hidden_units {
            if units < self.hidden_units {
                return Err(format!(
                    "hidden_units ({units}) cannot shrink below current hidden_units ({})",
                    self.hidden_units
                ));
            }
            if units > MAX_HIDDEN_UNITS {
                return Err(format!(
                    "hidden_units ({units}) exceeds maximum allowed ({MAX_HIDDEN_UNITS})"
                ));
            }
            candidate.hidden_units = units;
        }
        let mut parameters: BTreeMap<_, _> = self
            .parameters
            .iter()
            .map(|p| ((p.tensor, p.row, p.column), p.value))
            .collect();
        let mut seen = BTreeSet::new();
        for edit in &patch.edits {
            let resolved = edit.resolve(contract)?;
            candidate.check_coordinate(contract, resolved.tensor, resolved.row, resolved.column)?;
            let key = (resolved.tensor, resolved.row, resolved.column);
            let current_value = parameters.get(&key).copied().unwrap_or(0.0);
            if !seen.insert(key) || !resolved.value.is_finite() {
                return Err(format!("duplicate or nonfinite literal edit at {key:?}"));
            }
            if let Some(expected) = resolved.expected {
                if !expected.is_finite() || (current_value - expected).abs() > 1e-9 {
                    return Err(format!(
                        "conflicting expected value at {key:?}: current is {current_value}, expected {expected}"
                    ));
                }
            }
            parameters.insert(key, resolved.value);
        }
        candidate.parameters = parameters
            .into_iter()
            .map(|((tensor, row, column), value)| Parameter {
                tensor,
                row,
                column,
                value,
            })
            .collect();
        candidate.predecessor = Some(current);
        candidate.intent = patch.reason.clone();
        candidate.evidence = patch.evidence.clone();
        candidate.canonicalize();
        candidate.validate(contract)?;
        let disconnected_hidden_units: Vec<usize> = (0..candidate.hidden_units)
            .filter(|&unit| {
                let has_input = candidate
                    .parameters
                    .iter()
                    .any(|p| p.tensor == Tensor::Hidden && p.row == unit && p.value != 0.0);
                let has_output = candidate
                    .parameters
                    .iter()
                    .any(|p| p.tensor == Tensor::Output && p.column == unit && p.value != 0.0);
                !has_input || !has_output
            })
            .collect();
        if !disconnected_hidden_units.is_empty() {
            return Err(format!(
                "patch leaves disconnected hidden units {disconnected_hidden_units:?}: every hidden unit in 0..{} must have at least one nonzero input weight and at least one nonzero output weight",
                candidate.hidden_units
            ));
        }
        Ok(candidate)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FeatureValue {
    /// Signed normalized value in [-1,1]; null means explicitly unknown.
    pub value: Option<f64>,
    /// Exact verbatim colon-delimited handles supplied in the input (not JSON field paths or keys).
    pub evidence: Vec<String>,
    pub interpretation: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppraisalReconsideration {
    /// Your condition for reconsidering this situational appraisal. You interpret the text.
    pub condition: String,
    /// Optional UTC Unix second at which this appraisal ceases to supply current outputs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_unix: Option<i64>,
    /// Optional exact kind of the next incoming event addressed to you or broadcast to you in this activity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_kind: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AppraisalFeatureEntry {
    axis: String,
    #[serde(default)]
    value: Option<f64>,
    #[serde(default)]
    evidence: Vec<String>,
    interpretation: String,
}

fn deserialize_appraisal_features<'de, D>(
    deserializer: D,
) -> std::result::Result<BTreeMap<String, FeatureValue>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct AppraisalFeaturesVisitor;

    impl<'de> serde::de::Visitor<'de> for AppraisalFeaturesVisitor {
        type Value = BTreeMap<String, FeatureValue>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a map of appraisal features or an array of feature entries")
        }

        fn visit_map<M>(
            self,
            mut map: M,
        ) -> std::result::Result<Self::Value, M::Error>
        where
            M: serde::de::MapAccess<'de>,
        {
            let mut features = BTreeMap::new();
            while let Some((axis, feature)) = map.next_entry::<String, FeatureValue>()? {
                match features.entry(axis) {
                    std::collections::btree_map::Entry::Occupied(occ) => {
                        return Err(serde::de::Error::custom(format!(
                            "duplicate appraisal feature axis: {}",
                            occ.key()
                        )));
                    }
                    std::collections::btree_map::Entry::Vacant(vac) => {
                        vac.insert(feature);
                    }
                }
            }
            Ok(features)
        }

        fn visit_seq<A>(
            self,
            mut seq: A,
        ) -> std::result::Result<Self::Value, A::Error>
        where
            A: serde::de::SeqAccess<'de>,
        {
            let mut features = BTreeMap::new();
            while let Some(entry) = seq.next_element::<AppraisalFeatureEntry>()? {
                match features.entry(entry.axis) {
                    std::collections::btree_map::Entry::Occupied(occ) => {
                        return Err(serde::de::Error::custom(format!(
                            "duplicate appraisal feature axis: {}",
                            occ.key()
                        )));
                    }
                    std::collections::btree_map::Entry::Vacant(vac) => {
                        vac.insert(FeatureValue {
                            value: entry.value,
                            evidence: entry.evidence,
                            interpretation: entry.interpretation,
                        });
                    }
                }
            }
            Ok(features)
        }
    }

    deserializer.deserialize_any(AppraisalFeaturesVisitor)
}

#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Appraisal {
    /// Omitted axes remain explicitly unknown in the evaluation input mask.
    #[serde(default, deserialize_with = "deserialize_appraisal_features")]
    pub features: BTreeMap<String, FeatureValue>,
    /// Optional applicability for this appraisal. Reuse retains its original boundary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reconsideration: Option<AppraisalReconsideration>,
}
impl Appraisal {
    pub fn validate(&self, contract: &FeatureContract) -> Result<()> {
        if let Some(review) = &self.reconsideration {
            if review.condition.trim().is_empty() {
                return Err("An appraisal reconsideration needs your condition".into());
            }
            if review.event_kind.as_ref().is_some_and(|kind| kind.is_empty() || kind.trim() != kind) {
                return Err("Use an exact, nonblank event kind for appraisal reconsideration".into());
            }
        }
        for (id, feature) in &self.features {
            if !contract.inputs.iter().any(|axis| axis.id == *id)
                || feature
                    .value
                    .is_some_and(|v| !v.is_finite() || !(-1.0..=1.0).contains(&v))
                || feature.interpretation.trim().is_empty()
            {
                return Err(format!("invalid appraisal axis/value/interpretation: {id}"));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InputChannel {
    #[default]
    Value,
    Known,
}

/// Readable named-axis parameter edit. Resolves deterministically to exact
/// tensor coordinates without manual matrix indexing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
pub enum NamedEdit {
    /// Edit an output bias by output axis name (e.g. {"bias":"exploration","expected":0.0,"value":1.2}).
    Bias {
        bias: String,
        /// Pinned current value at this coordinate (required on `persona.patch`; pass 0.0 for currently-zero sparse entries; omit on `persona.initialize`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<f64>,
        value: f64,
    },
    /// Edit a direct input->output weight by axis names (e.g. {"output":"exploration","input":"evidence_conflict","expected":0.0,"value":0.55}).
    Direct {
        output: String,
        input: String,
        #[serde(default)]
        channel: InputChannel,
        /// Pinned current value at this coordinate (required on `persona.patch`; pass 0.0 for currently-zero sparse entries; omit on `persona.initialize`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<f64>,
        value: f64,
    },
    /// Edit a hidden-unit input weight by unit index and input axis name.
    HiddenInput {
        hidden_unit: usize,
        input: String,
        #[serde(default)]
        channel: InputChannel,
        /// Pinned current value at this coordinate (required on `persona.patch`; pass 0.0 for currently-zero sparse entries; omit on `persona.initialize`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<f64>,
        value: f64,
    },
    /// Edit a hidden-unit bias by unit index.
    HiddenBias {
        hidden_bias: usize,
        /// Pinned current value at this coordinate (required on `persona.patch`; pass 0.0 for currently-zero sparse entries; omit on `persona.initialize`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<f64>,
        value: f64,
    },
    /// Edit a hidden->output weight by output axis name and hidden unit index.
    HiddenOutput {
        output: String,
        hidden_unit: usize,
        /// Pinned current value at this coordinate (required on `persona.patch`; pass 0.0 for currently-zero sparse entries; omit on `persona.initialize`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected: Option<f64>,
        value: f64,
    },
}

/// Raw matrix coordinate edit (retained for exact coordinate addressing).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RawEdit {
    pub tensor: Tensor,
    pub row: usize,
    pub column: usize,
    /// Pinned current value at this coordinate (required on `persona.patch`; pass 0.0 for currently-zero sparse entries; omit on `persona.initialize`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected: Option<f64>,
    pub value: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum Edit {
    /// Preferred readable form using axis names (bias, direct output<-input, or hidden unit).
    Named(NamedEdit),
    /// Exact matrix coordinates (tensor, row, column).
    Raw(RawEdit),
}

pub struct ResolvedEdit {
    pub tensor: Tensor,
    pub row: usize,
    pub column: usize,
    pub expected: Option<f64>,
    pub value: f64,
}

impl Edit {
    pub fn expected(&self) -> Option<f64> {
        match self {
            Self::Raw(raw) => raw.expected,
            Self::Named(named) => match named {
                NamedEdit::Bias { expected, .. }
                | NamedEdit::Direct { expected, .. }
                | NamedEdit::HiddenInput { expected, .. }
                | NamedEdit::HiddenBias { expected, .. }
                | NamedEdit::HiddenOutput { expected, .. } => *expected,
            },
        }
    }

    pub fn resolve(&self, contract: &FeatureContract) -> Result<ResolvedEdit> {
        let out_idx = |name: &str| -> Result<usize> {
            contract
                .outputs
                .iter()
                .position(|a| a.id == name)
                .ok_or_else(|| format!("unknown output axis '{name}'"))
        };
        let in_col = |name: &str, channel: InputChannel| -> Result<usize> {
            let idx = contract
                .inputs
                .iter()
                .position(|a| a.id == name)
                .ok_or_else(|| format!("unknown input axis '{name}'"))?;
            Ok(idx * 2 + usize::from(channel == InputChannel::Known))
        };
        match self {
            Self::Raw(raw) => Ok(ResolvedEdit {
                tensor: raw.tensor,
                row: raw.row,
                column: raw.column,
                expected: raw.expected,
                value: raw.value,
            }),
            Self::Named(named) => match named {
                NamedEdit::Bias { bias, expected, value } => Ok(ResolvedEdit {
                    tensor: Tensor::Bias,
                    row: out_idx(bias)?,
                    column: 0,
                    expected: *expected,
                    value: *value,
                }),
                NamedEdit::Direct { output, input, channel, expected, value } => Ok(ResolvedEdit {
                    tensor: Tensor::Direct,
                    row: out_idx(output)?,
                    column: in_col(input, *channel)?,
                    expected: *expected,
                    value: *value,
                }),
                NamedEdit::HiddenInput { hidden_unit, input, channel, expected, value } => Ok(ResolvedEdit {
                    tensor: Tensor::Hidden,
                    row: *hidden_unit,
                    column: in_col(input, *channel)?,
                    expected: *expected,
                    value: *value,
                }),
                NamedEdit::HiddenBias { hidden_bias, expected, value } => Ok(ResolvedEdit {
                    tensor: Tensor::HiddenBias,
                    row: *hidden_bias,
                    column: 0,
                    expected: *expected,
                    value: *value,
                }),
                NamedEdit::HiddenOutput { output, hidden_unit, expected, value } => Ok(ResolvedEdit {
                    tensor: Tensor::Output,
                    row: out_idx(output)?,
                    column: *hidden_unit,
                    expected: *expected,
                    value: *value,
                }),
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ParameterPatch {
    pub expected_model: String,
    /// Optional new hidden-unit count (>= current) when adding nonlinear interaction units.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden_units: Option<usize>,
    /// Literal edits; every edit in a new `persona.patch` must specify a pinned finite `expected` value (0.0 for currently-zero sparse coordinates).
    pub edits: Vec<Edit>,
    pub reason: String,
    pub evidence: Vec<String>,
}

impl ParameterPatch {
    /// Enforce that every edit in a new `persona.patch` carries an explicit finite pinned
    /// `expected` value (pass `0.0` for currently-zero sparse coordinates), preventing blind
    /// overwrites while preserving compatibility with historical replay and `persona.initialize`.
    pub fn validate_pinned_expected(&self) -> Result<()> {
        if self.edits.is_empty() {
            return Err("patch requires at least one literal edit".into());
        }
        for (index, edit) in self.edits.iter().enumerate() {
            match edit.expected() {
                Some(v) if v.is_finite() => {}
                Some(_) => {
                    return Err(format!(
                        "patch.edits[{index}] has a nonfinite expected value"
                    ));
                }
                None => {
                    return Err(format!(
                        "patch.edits[{index}] must specify an explicit pinned expected value (pass 0.0 for a currently-zero sparse coordinate)"
                    ));
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Output {
    pub value: f64,
    pub bias: f64,
    pub direct: f64,
    pub interaction: f64,
}
struct ForwardPass {
    input: Vec<f64>,
    hidden_sums: Vec<f64>,
    outputs: BTreeMap<String, Output>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Evaluation {
    pub model: String,
    pub contract: String,
    pub appraisal: Appraisal,
    pub hidden: Vec<f64>,
    pub outputs: BTreeMap<String, Output>,
}

impl Evaluation {
    /// Effective inclinations supplied to reasoning. Arithmetic components stay
    /// in the retained trace, rather than becoming extra behavioral inputs.
    pub fn inclinations(&self) -> BTreeMap<String, f64> {
        self.outputs
            .iter()
            .map(|(name, output)| (name.clone(), output.value))
            .collect()
    }
}

pub(crate) fn clean_zero(v: f64) -> f64 {
    if v == 0.0 {
        0.0
    } else {
        v
    }
}

pub(crate) fn round3(v: f64) -> f64 {
    clean_zero((v * 1000.0).round() / 1000.0)
}

fn relu(v: f64) -> f64 {
    if v > 0.0 {
        v
    } else {
        0.0
    }
}

pub fn digest<T: Serialize>(value: &T) -> Result<String> {
    serde_json::to_vec(value)
        .map(|bytes| crate::store::sha256_bytes(&bytes))
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_accepts_raw_and_object_prefixed_expected_model() {
        let contract = FeatureContract::standard();
        let base = ModelPackage {
            version: 1,
            persona: "maya".into(),
            contract: contract.digest().unwrap(),
            predecessor: None,
            hidden_units: 0,
            parameters: Vec::new(),
            intent: "initial character".into(),
            evidence: Vec::new(),
        };
        let current = base.digest().unwrap();
        let make_patch = |expected_model: String| ParameterPatch {
            expected_model,
            hidden_units: None,
            edits: vec![Edit::Named(NamedEdit::Bias {
                bias: "exploration".into(),
                expected: Some(0.0),
                value: 0.4,
            })],
            reason: "increase exploration bias".into(),
            evidence: vec!["event:1".into()],
        };

        let patched_raw = base
            .patch(&contract, &make_patch(current.clone()))
            .expect("raw sha256 expected_model should be accepted");
        let patched_prefixed = base
            .patch(&contract, &make_patch(format!("object:{current}")))
            .expect("object:-prefixed expected_model should be accepted");
        let patched_trimmed = base
            .patch(&contract, &make_patch(format!("  object:{current}  ")))
            .expect("whitespace-padded object:-prefixed expected_model should be accepted");

        assert_eq!(patched_prefixed, patched_raw);
        assert_eq!(patched_trimmed, patched_raw);
        assert_eq!(
            patched_prefixed.predecessor.as_deref(),
            Some(current.as_str())
        );

        assert!(base
            .patch(&contract, &make_patch(format!("object:wrong-{current}")))
            .is_err());
        assert!(base
            .patch(&contract, &make_patch(format!("object:object:{current}")))
            .is_err());
    }

    #[test]
    fn appraisal_deserialization_rejects_duplicate_map_and_seq_axes() {
        let dup_map = r#"{
            "features": {
                "uncertainty": { "value": 0.2, "evidence": [], "interpretation": "first" },
                "uncertainty": { "value": 0.6, "evidence": [], "interpretation": "second" }
            }
        }"#;
        let err = serde_json::from_str::<Appraisal>(dup_map)
            .expect_err("duplicate map keys must be rejected");
        assert!(
            err.to_string().contains("duplicate appraisal feature axis"),
            "unexpected error: {err}"
        );

        let dup_seq = r#"{
            "features": [
                { "axis": "uncertainty", "value": 0.2, "evidence": [], "interpretation": "first" },
                { "axis": "uncertainty", "value": 0.6, "evidence": [], "interpretation": "second" }
            ]
        }"#;
        let err_seq = serde_json::from_str::<Appraisal>(dup_seq)
            .expect_err("duplicate seq axes must be rejected");
        assert!(
            err_seq
                .to_string()
                .contains("duplicate appraisal feature axis"),
            "unexpected error: {err_seq}"
        );

        let valid_map = r#"{
            "features": {
                "uncertainty": { "value": 0.2, "evidence": [], "interpretation": "clear" },
                "novelty": { "value": 0.5, "evidence": [], "interpretation": "new" }
            }
        }"#;
        let parsed: Appraisal =
            serde_json::from_str(valid_map).expect("unique map keys should parse");
        assert_eq!(parsed.features.len(), 2);
    }

    #[test]
    fn validate_enforces_max_hidden_units_and_max_weight_and_digest_rejects_nonfinite() {
        let contract = FeatureContract::standard();
        let contract_digest = contract.digest().unwrap();
        let make_pkg = |hidden_units: usize, parameters: Vec<Parameter>| ModelPackage {
            version: 1,
            persona: "maya".into(),
            contract: contract_digest.clone(),
            predecessor: None,
            hidden_units,
            parameters,
            intent: "bounds check".into(),
            evidence: Vec::new(),
        };

        let too_many_hidden = make_pkg(MAX_HIDDEN_UNITS + 1, Vec::new());
        let err_hidden = too_many_hidden
            .validate(&contract)
            .expect_err("hidden_units above MAX_HIDDEN_UNITS must fail");
        assert!(err_hidden.contains("hidden_units"), "unexpected err: {err_hidden}");

        let ok_hidden = make_pkg(MAX_HIDDEN_UNITS, Vec::new());
        assert!(ok_hidden.validate(&contract).is_ok());

        let huge_weight = make_pkg(
            0,
            vec![Parameter {
                tensor: Tensor::Bias,
                row: 0,
                column: 0,
                value: MAX_WEIGHT + 0.01,
            }],
        );
        let err_weight = huge_weight
            .validate(&contract)
            .expect_err("weight above MAX_WEIGHT must fail");
        assert!(err_weight.contains("exceeds maximum allowed"), "unexpected err: {err_weight}");

        let neg_huge_weight = make_pkg(
            0,
            vec![Parameter {
                tensor: Tensor::Direct,
                row: 0,
                column: 0,
                value: -1e308,
            }],
        );
        assert!(neg_huge_weight.validate(&contract).is_err());

        let boundary_weight = make_pkg(
            0,
            vec![Parameter {
                tensor: Tensor::Bias,
                row: 0,
                column: 0,
                value: -MAX_WEIGHT,
            }],
        );
        assert!(boundary_weight.validate(&contract).is_ok());

        let nan_pkg = make_pkg(
            0,
            vec![Parameter {
                tensor: Tensor::Bias,
                row: 0,
                column: 0,
                value: f64::NAN,
            }],
        );
        assert!(nan_pkg.digest().is_err());

        let inf_pkg = make_pkg(
            0,
            vec![Parameter {
                tensor: Tensor::Bias,
                row: 0,
                column: 0,
                value: f64::INFINITY,
            }],
        );
        assert!(inf_pkg.digest().is_err());
    }

    #[test]
    fn evaluate_normalizes_negative_zero_feature_digest() {
        let contract = FeatureContract::standard();
        let pkg = ModelPackage {
            version: 1,
            persona: "maya".into(),
            contract: contract.digest().unwrap(),
            predecessor: None,
            hidden_units: 0,
            parameters: vec![Parameter {
                tensor: Tensor::Direct,
                row: 0,
                column: 0,
                value: 0.6,
            }],
            intent: "neg zero test".into(),
            evidence: Vec::new(),
        };
        let make_appraisal = |val: f64| {
            let mut features = BTreeMap::new();
            features.insert(
                "uncertainty".to_owned(),
                FeatureValue {
                    value: Some(val),
                    evidence: vec!["event:1".into()],
                    interpretation: "neutral uncertainty".into(),
                },
            );
            Appraisal {
                features,
                reconsideration: None,
            }
        };

        let eval_pos = pkg.evaluate(&contract, &make_appraisal(0.0)).unwrap();
        let eval_neg = pkg.evaluate(&contract, &make_appraisal(-0.0)).unwrap();

        assert_eq!(eval_pos, eval_neg);
        assert!(
            eval_neg.appraisal.features["uncertainty"]
                .value
                .unwrap()
                .is_sign_positive()
        );
        assert_eq!(digest(&eval_pos).unwrap(), digest(&eval_neg).unwrap());
    }

    #[test]
    fn globally_dead_hidden_unit_excluded_from_appraisal_connections_and_numerical_digest() {
        let contract = FeatureContract::standard();
        let contract_digest = contract.digest().unwrap();
        let valence_col = contract
            .inputs
            .iter()
            .position(|a| a.id == "valence")
            .unwrap()
            * 2;
        let warmth_row = contract
            .outputs
            .iter()
            .position(|a| a.id == "warmth")
            .unwrap();

        let base_direct = ModelPackage {
            version: 1,
            persona: "maya".into(),
            contract: contract_digest.clone(),
            predecessor: None,
            hidden_units: 0,
            parameters: vec![Parameter {
                tensor: Tensor::Bias,
                row: warmth_row,
                column: 0,
                value: 0.3,
            }],
            intent: "base".into(),
            evidence: Vec::new(),
        };

        // Hidden unit 0: max_pre = -2.0 + |0.5| + max(0, 0.2) = -1.3 <= 0 -> globally dead.
        let dead_hidden = ModelPackage {
            version: 1,
            persona: "maya".into(),
            contract: contract_digest.clone(),
            predecessor: None,
            hidden_units: 1,
            parameters: vec![
                Parameter {
                    tensor: Tensor::Bias,
                    row: warmth_row,
                    column: 0,
                    value: 0.3,
                },
                Parameter {
                    tensor: Tensor::HiddenBias,
                    row: 0,
                    column: 0,
                    value: -2.0,
                },
                Parameter {
                    tensor: Tensor::Hidden,
                    row: 0,
                    column: valence_col,
                    value: 0.5,
                },
                Parameter {
                    tensor: Tensor::Hidden,
                    row: 0,
                    column: valence_col + 1,
                    value: 0.2,
                },
                Parameter {
                    tensor: Tensor::Output,
                    row: warmth_row,
                    column: 0,
                    value: 1.0,
                },
            ],
            intent: "dead hidden unit".into(),
            evidence: Vec::new(),
        };

        let conns_dead = dead_hidden.appraisal_connections(&contract).unwrap();
        assert!(
            !conns_dead.contains_key("valence"),
            "globally dead hidden unit must not register as wired: {conns_dead:?}"
        );
        assert_eq!(
            dead_hidden.numerical_digest(&contract).unwrap(),
            base_direct.numerical_digest(&contract).unwrap(),
            "globally dead hidden unit must not alter numerical_digest"
        );

        // Live unit: max_pre = -0.4 + |0.8| = +0.4 > 0 -> live!
        let mut live_hidden = dead_hidden;
        for p in &mut live_hidden.parameters {
            if p.tensor == Tensor::HiddenBias {
                p.value = -0.4;
            } else if p.tensor == Tensor::Hidden && p.column == valence_col {
                p.value = 0.8;
            }
        }
        let conns_live = live_hidden.appraisal_connections(&contract).unwrap();
        assert!(
            conns_live
                .get("valence")
                .is_some_and(|outs| outs.contains("warmth")),
            "live hidden unit must appear in appraisal_connections: {conns_live:?}"
        );
        assert_ne!(
            live_hidden.numerical_digest(&contract).unwrap(),
            base_direct.numerical_digest(&contract).unwrap(),
            "live connected hidden unit must alter numerical_digest"
        );
    }

    #[test]
    fn disconnected_hidden_units_rejected_in_patch_and_excluded_from_numerical_digest() {
        let contract = FeatureContract::standard();
        let contract_digest = contract.digest().unwrap();
        let base = ModelPackage {
            version: 1,
            persona: "maya".into(),
            contract: contract_digest.clone(),
            predecessor: None,
            hidden_units: 0,
            parameters: vec![Parameter {
                tensor: Tensor::Bias,
                row: 0,
                column: 0,
                value: 0.4,
            }],
            intent: "initial".into(),
            evidence: Vec::new(),
        };
        let base_digest = base.digest().unwrap();
        let base_num = base.numerical_digest(&contract).unwrap();

        // Incrementing hidden_units without wiring it must be rejected by patch.
        let noop_hidden_bump = ParameterPatch {
            expected_model: base_digest.clone(),
            hidden_units: Some(1),
            edits: vec![Edit::Named(NamedEdit::Bias {
                bias: "exploration".into(),
                expected: Some(0.4),
                value: 0.4,
            })],
            reason: "noop bump".into(),
            evidence: vec!["event:1".into()],
        };
        let err_empty = base
            .patch(&contract, &noop_hidden_bump)
            .expect_err("disconnected empty hidden unit must be rejected by patch");
        assert!(err_empty.contains("disconnected hidden units"), "err: {err_empty}");

        // Input-only hidden unit (no output weight) must be rejected by patch.
        let input_only_patch = ParameterPatch {
            expected_model: base_digest.clone(),
            hidden_units: Some(1),
            edits: vec![Edit::Named(NamedEdit::HiddenInput {
                hidden_unit: 0,
                input: "uncertainty".into(),
                channel: InputChannel::Value,
                expected: Some(0.0),
                value: 0.5,
            })],
            reason: "input only".into(),
            evidence: vec!["event:1".into()],
        };
        assert!(base.patch(&contract, &input_only_patch).is_err());

        // Properly wired hidden unit (input + output) succeeds and changes numerical_digest.
        let wired_patch = ParameterPatch {
            expected_model: base_digest,
            hidden_units: Some(1),
            edits: vec![
                Edit::Named(NamedEdit::HiddenInput {
                    hidden_unit: 0,
                    input: "uncertainty".into(),
                    channel: InputChannel::Value,
                    expected: Some(0.0),
                    value: 0.7,
                }),
                Edit::Named(NamedEdit::HiddenOutput {
                    output: "exploration".into(),
                    hidden_unit: 0,
                    expected: Some(0.0),
                    value: 0.6,
                }),
            ],
            reason: "add wired hidden unit".into(),
            evidence: vec!["event:1".into()],
        };
        let patched = base
            .patch(&contract, &wired_patch)
            .expect("wired hidden unit patch should succeed");
        assert_ne!(patched.numerical_digest(&contract).unwrap(), base_num);

        // Even if constructed directly, disconnected hidden units & their weights
        // must not change numerical_digest.
        let padded = ModelPackage {
            version: 1,
            persona: "maya".into(),
            contract: contract_digest,
            predecessor: None,
            hidden_units: 2,
            parameters: vec![
                Parameter {
                    tensor: Tensor::Bias,
                    row: 0,
                    column: 0,
                    value: 0.4,
                },
                Parameter {
                    tensor: Tensor::Hidden,
                    row: 1,
                    column: 0,
                    value: 0.9,
                },
                Parameter {
                    tensor: Tensor::HiddenBias,
                    row: 1,
                    column: 0,
                    value: 0.5,
                },
            ],
            intent: "padded with disconnected units".into(),
            evidence: Vec::new(),
        };
        assert_eq!(
            padded.numerical_digest(&contract).unwrap(),
            base_num,
            "disconnected hidden units must be excluded from numerical_digest"
        );
    }
}
