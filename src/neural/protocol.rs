use crate::persona_model::{Appraisal, ModelPackage, ParameterPatch};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Brief articulation of how active numerical character_state steers discretionary
/// choices in this decision, authored before work, operations, reply, and continuation.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CharacterStance {
    /// 1-3 distinct output inclination axis IDs from character_state.inclinations pulling priorities.
    #[schemars(length(min = 1))]
    #[schemars(extend("items" = {"type": "string", "minLength": 1}))]
    pub leading_drives: Vec<String>,
    /// 0-3 distinct low/restrained inclination axis IDs ([] when none; never repeat leading_drives).
    #[serde(default)]
    #[schemars(extend("items" = {"type": "string", "minLength": 1}))]
    pub restrained_axes: Vec<String>,
    /// One concise sentence naming how leading_drives and restrained_axes shape this turn's choices.
    #[schemars(length(min = 1))]
    pub discretionary_effect: String,
}

/// Short names belong to one response; persistent handles are resolved by the runtime.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DecisionV4 {
    /// Must be 4 (ModelPackage uses version 1).
    #[schemars(range(min = 4, max = 4))]
    pub version: u32,
    /// Copy the current snapshot's top-level invocation.
    pub invocation: String,
    /// Required on active-character decisions (null during initialization).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub character_stance: Option<CharacterStance>,
    pub work: WorkJudgment,
    /// Optional only when decision_continuity.work_choice_on_wait is present; omit or null otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_choice: Option<WorkChoice>,
    pub persona_maintenance: PersonalMaintenance,
    /// Optional behavioral takeaway for later turns, independent of numerical maintenance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub behavior: Option<super::development::practice::Choice>,
    /// Exact observed experiences considered for character maintenance on active decisions ([] valid).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub considered_experience: Option<Vec<String>>,
    /// Open development questions being examined in this decision.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub examining: Vec<super::development::Application>,
    pub asset_maintenance: Maintenance,
    pub next_model: NextModel,
    pub next_context: ContextChoice,
    /// User/requester message, or null when acting without a redundant user message. Does not pause the turn loop by itself.
    pub reply: Option<String>,
    /// Exact reply_targets/inbox/read handle for `reply`; MUST be null or omitted when `reply` is null/empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    pub operations: Vec<Operation>,
    pub continuation: Continuation,
}

/// An initial character has no earlier experience or active appraisal. Once
/// active, publish the same field obligations that adoption actually checks.
/// Keep the active schema invariant across turns (ignoring `_work_choice_available`
/// for active decisions; adoption enforces eligibility via `work_choice_on_wait`)
/// so the developer prefix caches cleanly across Turn 1 and later turns.
pub(super) fn decision_schema(active: bool, _work_choice_available: bool) -> super::Result<Value> {
    let mut schema = serde_json::to_value(schemars::schema_for!(DecisionV4))?;
    if let Some(obj) = schema.as_object_mut() {
        obj.remove("$schema");
        obj.remove("title");
    }
    if let Some(stance_props) = schema
        .pointer_mut("/$defs/CharacterStance/properties")
        .and_then(Value::as_object_mut)
    {
        if let Some(leading) = stance_props.get_mut("leading_drives").and_then(Value::as_object_mut) {
            leading.insert("maxItems".into(), json!(4));
        }
        if let Some(restrained) = stance_props.get_mut("restrained_axes").and_then(Value::as_object_mut) {
            restrained.insert("maxItems".into(), json!(6));
        }
    }
    {
        let required = schema["required"]
            .as_array_mut()
            .ok_or_else(|| super::failure("Decision schema is missing its required fields"))?;
        if !required.iter().any(|item| item.as_str() == Some("reply")) {
            if let Some(ops_pos) = required
                .iter()
                .position(|item| item.as_str() == Some("operations"))
            {
                required.insert(ops_pos, json!("reply"));
            } else {
                required.push(json!("reply"));
            }
        }
    }
    if active {
        let required = schema["required"]
            .as_array_mut()
            .ok_or_else(|| super::failure("Decision schema is missing its required fields"))?;
        if let Some(work_pos) = required.iter().position(|item| item.as_str() == Some("work")) {
            required.insert(work_pos, json!("character_stance"));
        } else {
            required.push(json!("character_stance"));
        }
        if let Some(asset_pos) = required
            .iter()
            .position(|item| item.as_str() == Some("asset_maintenance"))
        {
            required.insert(asset_pos, json!("considered_experience"));
        } else {
            required.push(json!("considered_experience"));
        }
        let (stance_ref, stance_ptr) = if schema
            .get("$defs")
            .and_then(|defs| defs.get("CharacterStance"))
            .is_some()
        {
            ("#/$defs/CharacterStance", "/$defs/CharacterStance")
        } else {
            ("#/definitions/CharacterStance", "/definitions/CharacterStance")
        };
        schema["properties"]["character_stance"] = json!({
            "$ref": stance_ref,
            "description": "Required for every active-character decision: state leading drives, restrained axes, and concrete discretionary effect before work, operations, reply, and continuation."
        });
        if let Some(stance_def) = schema
            .pointer_mut(stance_ptr)
            .and_then(Value::as_object_mut)
        {
            let stance_required = stance_def
                .entry("required")
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .ok_or_else(|| {
                    super::failure("CharacterStance schema is missing its required fields")
                })?;
            if !stance_required
                .iter()
                .any(|item| item.as_str() == Some("restrained_axes"))
            {
                stance_required.push(json!("restrained_axes"));
            }
            if let Some(restrained) = stance_def
                .get_mut("properties")
                .and_then(Value::as_object_mut)
                .and_then(|props| props.get_mut("restrained_axes"))
                .and_then(Value::as_object_mut)
            {
                restrained.remove("default");
            }
        }
        schema["properties"]["considered_experience"]["type"] = json!("array");
        if let Some(obj) = schema["properties"]["considered_experience"].as_object_mut() {
            obj.remove("default");
        }
        // Ensure AppraisalChoice::Baseline lists "reason" as required (keeping
        // #[serde(default)] on the Rust type so historical v<6 records parse).
        let appraisal_ptr = if schema
            .get("$defs")
            .and_then(|defs| defs.get("AppraisalChoice"))
            .is_some()
        {
            "/$defs/AppraisalChoice"
        } else {
            "/definitions/AppraisalChoice"
        };
        if let Some(appraisal_def) = schema
            .pointer_mut(appraisal_ptr)
            .and_then(Value::as_object_mut)
        {
            for branch_key in ["oneOf", "anyOf"] {
                if let Some(variants) = appraisal_def
                    .get_mut(branch_key)
                    .and_then(Value::as_array_mut)
                {
                    for variant in variants {
                        if variant_kind_is(variant, "baseline") {
                            if let Some(v_obj) = variant.as_object_mut() {
                                ensure_required(v_obj, "reason");
                                if let Some(reason) = v_obj
                                    .get_mut("properties")
                                    .and_then(Value::as_object_mut)
                                    .and_then(|p| p.get_mut("reason"))
                                    .and_then(Value::as_object_mut)
                                {
                                    reason.remove("default");
                                }
                            }
                        }
                    }
                }
            }
        }
        // persona.evaluate is itself an explicit appraisal choice. It can
        // replace next_context.appraisal, but never considered_experience.
        schema["if"] = json!({"properties":{"operations":{"not":{"contains":{
            "type":"object","properties":{"tool":{"const":"persona.evaluate"}},"required":["tool"]
        }}}}});
        schema["then"] = json!({"properties":{"next_context":{
            "required":["appraisal"],"properties":{"appraisal":{"type":"object"}}
        }}});
        // Always include the pursue->ready constraint and allow nullable work_choice on active
        // decisions so the developer prefix does not mutate between turn 1 and later turns;
        // adoption enforces eligibility against decision_continuity.work_choice_on_wait.
        schema["allOf"] = json!([{
            "if":{"required":["work_choice"],"properties":{"work_choice":{"type":"object","properties":{
                "independent":{"properties":{"kind":{"const":"pursue"}}}
            }}}},
            "then":{"properties":{"continuation":{"properties":{"kind":{"const":"ready"}}}}}
        }]);
    }
    Ok(schema)
}

fn variant_kind_is(variant: &Value, expected: &str) -> bool {
    let Some(kind) = variant.pointer("/properties/kind") else {
        return false;
    };
    kind.get("const").and_then(Value::as_str) == Some(expected)
        || kind
            .get("enum")
            .and_then(Value::as_array)
            .is_some_and(|vals| vals.len() == 1 && vals[0].as_str() == Some(expected))
}

fn ensure_required(obj: &mut serde_json::Map<String, Value>, field: &str) {
    if let Some(arr) = obj
        .entry("required")
        .or_insert_with(|| json!([]))
        .as_array_mut()
    {
        if !arr.iter().any(|v| v.as_str() == Some(field)) {
            arr.push(json!(field));
        }
    }
}

fn strip_gbnf_annotations(value: &mut Value) {
    match value {
        Value::Object(map) => {
            // Unwrap schemars-style single-element `allOf: [{"$ref": "..."}]` before removing `allOf`.
            if !map.contains_key("$ref") {
                if let Some(ref_val) = map
                    .get("allOf")
                    .and_then(Value::as_array)
                    .filter(|arr| arr.len() == 1)
                    .and_then(|arr| arr[0].as_object())
                    .filter(|obj| {
                        obj.keys().all(|k| {
                            matches!(k.as_str(), "$ref" | "description" | "title" | "$comment")
                        })
                    })
                    .and_then(|obj| obj.get("$ref"))
                    .filter(|v| v.is_string())
                    .cloned()
                {
                    map.insert("$ref".into(), ref_val);
                }
            }
            for key in [
                "if",
                "then",
                "else",
                "allOf",
                "$schema",
                "$comment",
                "description",
                "default",
                "title",
                "format",
                "examples",
                "readOnly",
                "writeOnly",
                "deprecated",
                "uniqueItems",
            ] {
                map.remove(key);
            }
            for (k, v) in map.iter_mut() {
                if matches!(k.as_str(), "properties" | "$defs" | "definitions") {
                    if let Some(inner) = v.as_object_mut() {
                        for prop_schema in inner.values_mut() {
                            strip_gbnf_annotations(prop_schema);
                        }
                    }
                } else {
                    strip_gbnf_annotations(v);
                }
            }
        }
        Value::Array(items) => {
            for v in items {
                strip_gbnf_annotations(v);
            }
        }
        _ => {}
    }
}

fn collect_def_refs(value: &Value, ref_prefix: &str, out: &mut std::collections::BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            if let Some(target) = map.get("$ref").and_then(Value::as_str) {
                if let Some(name) = target.strip_prefix(ref_prefix) {
                    out.insert(name.to_owned());
                }
            }
            for (k, v) in map {
                if k != "$defs" && k != "definitions" {
                    collect_def_refs(v, ref_prefix, out);
                }
            }
        }
        Value::Array(items) => {
            for v in items {
                collect_def_refs(v, ref_prefix, out);
            }
        }
        _ => {}
    }
}

fn rewrite_tool_schema_refs(value: &mut Value, defs_key: &str, prefix: &str) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(r)) = map.get_mut("$ref") {
                for base in ["#/$defs/", "#/definitions/"] {
                    if let Some(name) = r.strip_prefix(base) {
                        *r = format!("#/{defs_key}/{prefix}__{name}");
                        break;
                    }
                }
            }
            for child in map.values_mut() {
                rewrite_tool_schema_refs(child, defs_key, prefix);
            }
        }
        Value::Array(items) => {
            for item in items {
                rewrite_tool_schema_refs(item, defs_key, prefix);
            }
        }
        _ => {}
    }
}

type CachedToolBranch = (Value, Vec<(String, Value)>);

fn build_one_tool_branch(name: &str, defs_key: &str) -> CachedToolBranch {
    let mut inp = super::tools::describe_cached_ref(name)
        .ok()
        .and_then(|desc| desc.get("inputs").cloned())
        .unwrap_or_else(|| json!({"type": "object"}));
    strip_gbnf_annotations(&mut inp);
    let prefix = format!(
        "tool_{}",
        name.chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect::<String>()
    );
    let mut sub_entries = Vec::new();
    if let Some(obj) = inp.as_object_mut() {
        for sub_key in ["$defs", "definitions"] {
            if let Some(Value::Object(sub_defs)) = obj.remove(sub_key) {
                for (k, mut v) in sub_defs {
                    rewrite_tool_schema_refs(&mut v, defs_key, &prefix);
                    sub_entries.push((format!("{prefix}__{k}"), v));
                }
            }
        }
    }
    rewrite_tool_schema_refs(&mut inp, defs_key, &prefix);
    let branch = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["tool", "id", "input"],
        "properties": {
            "tool": {"const": name},
            "id": {"type": "string", "minLength": 1},
            "input": inp
        }
    });
    (branch, sub_entries)
}

static CACHED_GBNF_TOOL_BRANCHES: std::sync::OnceLock<
    std::collections::HashMap<&'static str, CachedToolBranch>,
> = std::sync::OnceLock::new();

fn typed_tool_operation_branches(
    tools: &[String],
    defs_key: &str,
    hoisted_defs: &mut serde_json::Map<String, Value>,
) -> Vec<Value> {
    let mut branches = Vec::with_capacity(tools.len());
    if defs_key == "$defs" {
        let cache = CACHED_GBNF_TOOL_BRANCHES.get_or_init(|| {
            let mut m = std::collections::HashMap::with_capacity(super::tools::NAMES.len());
            for &(n, _) in super::tools::NAMES {
                m.insert(n, build_one_tool_branch(n, "$defs"));
            }
            m
        });
        for name in tools {
            if let Some((branch, defs)) = cache.get(name.as_str()) {
                for (k, v) in defs {
                    hoisted_defs.insert(k.clone(), v.clone());
                }
                branches.push(branch.clone());
            } else {
                let (branch, defs) = build_one_tool_branch(name, defs_key);
                for (k, v) in defs {
                    hoisted_defs.insert(k, v);
                }
                branches.push(branch);
            }
        }
        return branches;
    }
    for name in tools {
        let (branch, defs) = build_one_tool_branch(name, defs_key);
        for (k, v) in defs {
            hoisted_defs.insert(k, v);
        }
        branches.push(branch);
    }
    branches
}

fn prune_unreachable_defs(schema: &mut Value, defs_key: &str) {
    let ref_prefix = format!("#/{defs_key}/");
    let mut reachable = std::collections::BTreeSet::new();
    collect_def_refs(schema, &ref_prefix, &mut reachable);
    let mut queue: Vec<String> = reachable.iter().cloned().collect();
    while let Some(name) = queue.pop() {
        if let Some(def_val) = schema.get(defs_key).and_then(|d| d.get(&name)) {
            let mut found = std::collections::BTreeSet::new();
            collect_def_refs(def_val, &ref_prefix, &mut found);
            for next in found {
                if reachable.insert(next.clone()) {
                    queue.push(next);
                }
            }
        }
    }
    if let Some(defs) = schema.get_mut(defs_key).and_then(Value::as_object_mut) {
        defs.retain(|k, _| reachable.contains(k));
    }
}

fn dedup_strings(items: &[String]) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if seen.insert(item.as_str()) {
            out.push(item.clone());
        }
    }
    out
}

fn named_edit_schema(in_axes: &[&str], out_axes: &[&str]) -> Value {
    json!({
        "oneOf": [
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["bias", "value"],
                "properties": {
                    "bias": {"type": "string", "enum": out_axes},
                    "expected": {"anyOf": [{"type": "null"}, {"type": "number"}]},
                    "value": {"type": "number"}
                }
            },
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["output", "input", "value"],
                "properties": {
                    "output": {"type": "string", "enum": out_axes},
                    "input": {"type": "string", "enum": in_axes},
                    "channel": {"type": "string", "enum": ["value", "known"]},
                    "expected": {"anyOf": [{"type": "null"}, {"type": "number"}]},
                    "value": {"type": "number"}
                }
            },
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["hidden_unit", "input", "value"],
                "properties": {
                    "hidden_unit": {"type": "integer", "minimum": 0},
                    "input": {"type": "string", "enum": in_axes},
                    "channel": {"type": "string", "enum": ["value", "known"]},
                    "expected": {"anyOf": [{"type": "null"}, {"type": "number"}]},
                    "value": {"type": "number"}
                }
            },
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["hidden_bias", "value"],
                "properties": {
                    "hidden_bias": {"type": "integer", "minimum": 0},
                    "expected": {"anyOf": [{"type": "null"}, {"type": "number"}]},
                    "value": {"type": "number"}
                }
            },
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["output", "hidden_unit", "value"],
                "properties": {
                    "output": {"type": "string", "enum": out_axes},
                    "hidden_unit": {"type": "integer", "minimum": 0},
                    "expected": {"anyOf": [{"type": "null"}, {"type": "number"}]},
                    "value": {"type": "number"}
                }
            }
        ]
    })
}

fn practice_action_schema() -> Value {
    json!({
        "oneOf": [
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["kind"],
                "properties": {
                    "kind": {"const": "reply"}
                }
            },
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["kind", "id"],
                "properties": {
                    "kind": {"const": "operation"},
                    "id": {"type": "string", "minLength": 1}
                }
            }
        ]
    })
}

pub struct LocalLlmSchemaContext<'a> {
    pub active: bool,
    pub accepted: bool,
    pub context_recovery: bool,
    pub invocation: &'a str,
    pub actor: &'a str,
    pub work_id: &'a str,
    pub active_model: Option<&'a str>,
    pub now_unix: i64,
    pub contract_digest: &'a str,
    pub available_tools: &'a [String],
    pub evidence_refs: &'a [String],
    pub readable_refs: &'a [String],
    pub exp_refs: &'a [String],
    pub observed_call_refs: &'a [String],
    pub observed_event_refs: &'a [String],
    pub observed_dev_refs: &'a [String],
    pub examinable_dev_refs: &'a [String],
    pub action_outcome_refs: &'a [String],
    pub work_choice_basis_refs: &'a [String],
    pub candidate_refs: &'a [String],
    pub activatable_candidates: &'a [String],
    pub rollback_ancestors: &'a [String],
    pub reply_targets: &'a [String],
    pub work_choice_available: bool,
    pub can_reuse_evaluation: bool,
    pub last_eval_ref: Option<&'a str>,
    pub has_persona_maint_tools: bool,
    pub legal_leading_axes: &'a [String],
    pub legal_restrained_axes: &'a [String],
    pub eligible_settled_refs: &'a [String],
    pub eligible_pub_peers: &'a [String],
    pub open_human_request_refs: &'a [String],
}

/// Build a compact, GBNF-clean DecisionV4 wire schema for `AccessMode::LocalLlm`
/// only (never used for cloud providers). Strips non-structural annotations,
/// replaces boolean `Operation.input: true` with `{"type": "object"}`, pins
/// `version` and `invocation`, constrains handles/tools/axes to exact supplied
/// snapshot enums (preventing regex loops and invalid-reference rejections on
/// small open-weight models), prunes unreachable `$defs`, and enforces
/// `next_context.appraisal` + `AppraisalChoice::Baseline.reason` on active turns.
static CACHED_STRIPPED_DECISION_SCHEMAS: std::sync::OnceLock<Option<(Value, Value)>> =
    std::sync::OnceLock::new();

/// Static Unix-second bounds for GBNF/llguidance/xgrammar cacheability.
/// Produces a compact 2-branch 10-digit regex (`1[7-9][0-9]{8}|[2-3][0-9]{9}`)
/// that blocks millisecond hallucinations without mutating per wall-clock second;
/// Rust adoption (`operations.rs`) enforces exact `now()` bounds.
const STATIC_UNIX_SECONDS_MIN: i64 = 1_700_000_000;
const STATIC_UNIX_SECONDS_MAX: i64 = 3_999_999_999;

/// Primary hot-path active tools that always receive full typed input schemas
/// inside `Operation` `oneOf` when present in `ctx.available_tools`.
const PRIMARY_TYPED_OPERATION_TOOLS: &[&str] = &[
    "asset.import",
    "asset.read",
    "asset.register",
    "command.local",
    "peer.message",
    "result.deliver",
    "tools.describe",
    "web.browse",
    "web.fetch",
    "web.search",
    "workspace.edit",
    "workspace.list",
    "workspace.open",
    "workspace.write",
];

/// Background sticky and open-development tools auto-populated into
/// `snapshot.tool_names`. When `available_tools` exceeds the hot-path budget,
/// these collapse into one compact enum-validated `Operation` branch (full typed
/// input validation still runs at adoption via `tools::validate`), cutting
/// `Operation` `oneOf` from 30-40+ branches down to ~10-15 while keeping any
/// explicitly requested specialized tool (outside this set) fully typed.
const BACKGROUND_STICKY_TOOLS: &[&str] = &[
    "asset.list",
    "asset.organize",
    "asset.save",
    "asset.search",
    "development.close",
    "development.update",
    "experience.search",
    "image.read",
    "peer.invite",
    "persona.assess",
    "persona.paths",
    "persona.read",
    "persona.replay_input",
    "persona.revision_uses",
    "result.review",
    "tools.search",
    "work.agreement_position",
    "work.agreements",
    "work.handoff",
    "work.outcome",
    "work.propose_agreement",
    "workspace.bundle",
    "workspace.find",
];

/// Lean hot-path typed tool subset during `context_recovery`.
const RECOVERY_TYPED_OPERATION_TOOLS: &[&str] = &[
    "asset.read",
    "asset.register",
    "command.local",
    "peer.message",
    "result.deliver",
    "tools.describe",
    "workspace.list",
    "workspace.open",
    "workspace.write",
];

#[derive(Clone, PartialEq, Eq)]
struct LocalLlmSchemaTemplateKey {
    active: bool,
    accepted: bool,
    context_recovery: bool,
    actor: String,
    work_id: String,
    active_model: Option<String>,
    contract_digest: String,
    available_tools: Vec<String>,
    evidence_refs: Vec<String>,
    readable_refs: Vec<String>,
    exp_refs: Vec<String>,
    observed_call_refs: Vec<String>,
    observed_event_refs: Vec<String>,
    observed_dev_refs: Vec<String>,
    examinable_dev_refs: Vec<String>,
    action_outcome_refs: Vec<String>,
    work_choice_basis_refs: Vec<String>,
    candidate_refs: Vec<String>,
    activatable_candidates: Vec<String>,
    rollback_ancestors: Vec<String>,
    reply_targets: Vec<String>,
    work_choice_available: bool,
    can_reuse_evaluation: bool,
    has_persona_maint_tools: bool,
    legal_leading_axes: Vec<String>,
    legal_restrained_axes: Vec<String>,
    eligible_settled_refs: Vec<String>,
    eligible_pub_peers: Vec<String>,
    open_human_request_refs: Vec<String>,
}

impl LocalLlmSchemaTemplateKey {
    fn from_ctx(ctx: &LocalLlmSchemaContext<'_>) -> Self {
        Self {
            active: ctx.active,
            accepted: ctx.accepted,
            context_recovery: ctx.context_recovery,
            // `actor` and `contract_digest` only appear in the bootstrap schema;
            // normalize them on active turns so sibling personas share template hits.
            actor: if ctx.active {
                String::new()
            } else {
                ctx.actor.to_owned()
            },
            work_id: ctx.work_id.to_owned(),
            active_model: ctx.active.then(|| ctx.active_model.map(str::to_owned)).flatten(),
            contract_digest: if ctx.active {
                String::new()
            } else {
                ctx.contract_digest.to_owned()
            },
            available_tools: ctx.available_tools.to_vec(),
            evidence_refs: ctx.evidence_refs.to_vec(),
            readable_refs: ctx.readable_refs.to_vec(),
            exp_refs: ctx.exp_refs.to_vec(),
            observed_call_refs: ctx.observed_call_refs.to_vec(),
            observed_event_refs: ctx.observed_event_refs.to_vec(),
            observed_dev_refs: ctx.observed_dev_refs.to_vec(),
            examinable_dev_refs: ctx.examinable_dev_refs.to_vec(),
            action_outcome_refs: ctx.action_outcome_refs.to_vec(),
            work_choice_basis_refs: ctx.work_choice_basis_refs.to_vec(),
            candidate_refs: ctx.candidate_refs.to_vec(),
            activatable_candidates: ctx.activatable_candidates.to_vec(),
            rollback_ancestors: ctx.rollback_ancestors.to_vec(),
            reply_targets: ctx.reply_targets.to_vec(),
            work_choice_available: ctx.work_choice_available,
            can_reuse_evaluation: ctx.can_reuse_evaluation,
            has_persona_maint_tools: ctx.has_persona_maint_tools,
            legal_leading_axes: ctx.legal_leading_axes.to_vec(),
            legal_restrained_axes: ctx.legal_restrained_axes.to_vec(),
            eligible_settled_refs: ctx.eligible_settled_refs.to_vec(),
            eligible_pub_peers: ctx.eligible_pub_peers.to_vec(),
            open_human_request_refs: ctx.open_human_request_refs.to_vec(),
        }
    }

    fn matches_ctx(&self, ctx: &LocalLlmSchemaContext<'_>) -> bool {
        self.active == ctx.active
            && self.accepted == ctx.accepted
            && self.context_recovery == ctx.context_recovery
            && self.work_choice_available == ctx.work_choice_available
            && self.can_reuse_evaluation == ctx.can_reuse_evaluation
            && self.has_persona_maint_tools == ctx.has_persona_maint_tools
            && (ctx.active || self.actor == ctx.actor)
            && self.work_id == ctx.work_id
            && (if ctx.active {
                self.active_model.as_deref() == ctx.active_model
            } else {
                self.active_model.is_none()
            })
            && (ctx.active || self.contract_digest == ctx.contract_digest)
            && self.available_tools == ctx.available_tools
            && self.evidence_refs == ctx.evidence_refs
            && self.readable_refs == ctx.readable_refs
            && self.exp_refs == ctx.exp_refs
            && self.observed_call_refs == ctx.observed_call_refs
            && self.observed_event_refs == ctx.observed_event_refs
            && self.observed_dev_refs == ctx.observed_dev_refs
            && self.examinable_dev_refs == ctx.examinable_dev_refs
            && self.action_outcome_refs == ctx.action_outcome_refs
            && self.work_choice_basis_refs == ctx.work_choice_basis_refs
            && self.candidate_refs == ctx.candidate_refs
            && self.activatable_candidates == ctx.activatable_candidates
            && self.rollback_ancestors == ctx.rollback_ancestors
            && self.reply_targets == ctx.reply_targets
            && self.legal_leading_axes == ctx.legal_leading_axes
            && self.legal_restrained_axes == ctx.legal_restrained_axes
            && self.eligible_settled_refs == ctx.eligible_settled_refs
            && self.eligible_pub_peers == ctx.eligible_pub_peers
            && self.open_human_request_refs == ctx.open_human_request_refs
    }
}

fn patch_schema_invocation(schema: &mut Value, invocation: &str) {
    if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        props.insert("invocation".into(), json!({"const": invocation}));
    }
    if let Some(branches) = schema.get_mut("oneOf").and_then(Value::as_array_mut) {
        for branch in branches {
            if let Some(props) = branch.get_mut("properties").and_then(Value::as_object_mut) {
                props.insert("invocation".into(), json!({"const": invocation}));
            }
        }
    }
}

fn cached_typed_tool_operation_branches(
    filtered_tools: &[String],
    defs_key: &str,
) -> (Vec<Value>, serde_json::Map<String, Value>) {
    const CAP: usize = 32;
    static CACHE: std::sync::OnceLock<
        std::sync::Mutex<
            std::collections::VecDeque<(
                Vec<String>,
                String,
                Vec<Value>,
                serde_json::Map<String, Value>,
            )>,
        >,
    > = std::sync::OnceLock::new();
    let cache = CACHE
        .get_or_init(|| std::sync::Mutex::new(std::collections::VecDeque::with_capacity(CAP)));
    {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = guard
            .iter()
            .rposition(|(tools, dk, _, _)| dk == defs_key && tools.as_slice() == filtered_tools)
        {
            let branches = guard[pos].2.clone();
            let defs = guard[pos].3.clone();
            if pos + 1 < guard.len() {
                if let Some(entry) = guard.remove(pos) {
                    guard.push_back(entry);
                }
            }
            return (branches, defs);
        }
    }
    let mut hoisted = serde_json::Map::new();
    let branches = typed_tool_operation_branches(filtered_tools, defs_key, &mut hoisted);
    {
        let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= CAP {
            guard.pop_front();
        }
        guard.push_back((
            filtered_tools.to_vec(),
            defs_key.to_owned(),
            branches.clone(),
            hoisted.clone(),
        ));
    }
    (branches, hoisted)
}

pub fn local_llm_decision_schema(ctx: &LocalLlmSchemaContext<'_>) -> Value {
    const TEMPLATE_CAP: usize = 32;
    static TEMPLATE_CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::VecDeque<(LocalLlmSchemaTemplateKey, Value)>>,
    > = std::sync::OnceLock::new();
    let tcache = TEMPLATE_CACHE.get_or_init(|| {
        std::sync::Mutex::new(std::collections::VecDeque::with_capacity(TEMPLATE_CAP))
    });
    {
        let mut guard = tcache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = guard.iter().rposition(|(k, _)| k.matches_ctx(ctx)) {
            let mut out = guard[pos].1.clone();
            if pos + 1 < guard.len() {
                if let Some(entry) = guard.remove(pos) {
                    guard.push_back(entry);
                }
            }
            drop(guard);
            patch_schema_invocation(&mut out, ctx.invocation);
            return out;
        }
    }
    let built = build_local_llm_decision_schema_uncached(ctx);
    {
        let mut guard = tcache.lock().unwrap_or_else(|e| e.into_inner());
        if guard.len() >= TEMPLATE_CAP {
            guard.pop_front();
        }
        guard.push_back((LocalLlmSchemaTemplateKey::from_ctx(ctx), built.clone()));
    }
    built
}

fn build_local_llm_decision_schema_uncached(ctx: &LocalLlmSchemaContext<'_>) -> Value {
    let cached_pair = CACHED_STRIPPED_DECISION_SCHEMAS.get_or_init(|| {
        let mut inactive = decision_schema(false, false).ok()?;
        strip_gbnf_annotations(&mut inactive);
        let mut active = decision_schema(true, false).ok()?;
        strip_gbnf_annotations(&mut active);
        Some((inactive, active))
    });
    let Some((inactive_tpl, active_tpl)) = cached_pair.as_ref() else {
        return crate::provider::json_object_schema();
    };
    let mut schema = if ctx.active {
        active_tpl.clone()
    } else {
        inactive_tpl.clone()
    };
    let defs_key = if schema.get("$defs").is_some() {
        "$defs"
    } else {
        "definitions"
    };

    if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        props.insert("version".into(), json!({"const": 4}));
        props.insert("invocation".into(), json!({"const": ctx.invocation}));
    }

    let contract = crate::persona_model::FeatureContract::standard_ref();
    let in_axes: Vec<&str> = contract.inputs.iter().map(|a| a.id.as_str()).collect();
    let out_axes: Vec<&str> = contract.outputs.iter().map(|a| a.id.as_str()).collect();

    let evidence_refs: Vec<String> = {
        let filtered: Vec<String> = if ctx.active {
            // Pre-decision appraisal probe handles (`experience:appr-*`) are not readable
            // experiences in decision scope; keep only real event/call/record handles.
            ctx.evidence_refs
                .iter()
                .filter(|r| !r.starts_with("experience:appr-"))
                .cloned()
                .collect()
        } else {
            // Bootstrap tool_result events are not exposed through experience::read;
            // defensively exclude experience:* on bootstrap turns.
            ctx.evidence_refs
                .iter()
                .filter(|r| !r.starts_with("experience:"))
                .cloned()
                .collect()
        };
        dedup_strings(&filtered)
    };
    let readable_refs = dedup_strings(ctx.readable_refs);
    let exp_refs = dedup_strings(ctx.exp_refs);
    let observed_call_refs = dedup_strings(ctx.observed_call_refs);
    let observed_event_refs = dedup_strings(ctx.observed_event_refs);
    let observed_dev_refs = dedup_strings(ctx.observed_dev_refs);
    let examinable_dev_refs = dedup_strings(ctx.examinable_dev_refs);
    let action_outcome_refs = dedup_strings(ctx.action_outcome_refs);
    let work_choice_basis_refs = dedup_strings(ctx.work_choice_basis_refs);
    let candidate_refs = dedup_strings(ctx.candidate_refs);
    let activatable_candidates = dedup_strings(ctx.activatable_candidates);
    let rollback_ancestors = dedup_strings(ctx.rollback_ancestors);
    let reply_targets = dedup_strings(ctx.reply_targets);
    let legal_leading_axes = dedup_strings(ctx.legal_leading_axes);
    let legal_restrained_axes = dedup_strings(ctx.legal_restrained_axes);
    let eligible_settled_refs = dedup_strings(ctx.eligible_settled_refs);
    let eligible_pub_peers = dedup_strings(ctx.eligible_pub_peers);

    if let Some(work_props) = schema
        .get_mut(defs_key)
        .and_then(|d| d.get_mut("WorkJudgment"))
        .and_then(|w| w.get_mut("properties"))
        .and_then(Value::as_object_mut)
    {
        work_props.insert("reason".into(), json!({"type": "string", "minLength": 1}));
        if evidence_refs.is_empty() {
            work_props.insert("evidence".into(), json!({"type": "array", "maxItems": 0}));
        } else {
            work_props.insert(
                "evidence".into(),
                json!({
                    "type": "array",
                    "maxItems": 6,
                    "items": {"type": "string", "enum": evidence_refs}
                }),
            );
        }
        work_props.insert(
            "remaining".into(),
            json!({"type": "array", "maxItems": 6, "items": {"type": "string"}}),
        );
    }

    if let Some(feat_props) = schema
        .get_mut(defs_key)
        .and_then(|d| d.get_mut("FeatureValue"))
        .and_then(|f| f.get_mut("properties"))
        .and_then(Value::as_object_mut)
    {
        feat_props.insert(
            "value".into(),
            json!({"type": "number", "minimum": -1.0, "maximum": 1.0}),
        );
        if evidence_refs.is_empty() {
            feat_props.insert("evidence".into(), json!({"type": "array", "maxItems": 0}));
        } else {
            feat_props.insert(
                "evidence".into(),
                json!({
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 4,
                    "items": {"type": "string", "enum": evidence_refs}
                }),
            );
        }
        feat_props.insert(
            "interpretation".into(),
            json!({"type": "string", "minLength": 1}),
        );
    }

    if let Some(appr_props) = schema
        .get_mut(defs_key)
        .and_then(|d| d.get_mut("Appraisal"))
        .and_then(|a| a.get_mut("properties"))
        .and_then(Value::as_object_mut)
    {
        // Compact map schema instead of an 18-key optional property chain
        // (avoids 2^18 prefix-optionality GBNF/llguidance blowup); Rust
        // adoption (`Appraisal::validate`) strictly validates axis IDs.
        appr_props.insert(
            "features".into(),
            json!({
                "type": "object",
                "additionalProperties": {"$ref": format!("#/{defs_key}/FeatureValue")}
            }),
        );
    }

    if let Some(rec_props) = schema
        .get_mut(defs_key)
        .and_then(|d| d.get_mut("AppraisalReconsideration"))
        .and_then(|r| r.get_mut("properties"))
        .and_then(Value::as_object_mut)
    {
        rec_props.insert("condition".into(), json!({"type": "string", "minLength": 1}));
        rec_props.insert(
            "event_kind".into(),
            json!({"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]}),
        );
    }

    let excluded_active_tool = |t: &str| {
        t == "persona.evaluate"
            || t == "persona.initialize"
            || (ctx.accepted && t == "peer.respond")
            || (ctx.context_recovery
                && (t.starts_with("persona.") || t.starts_with("development.")))
            || (!ctx.has_persona_maint_tools && t == "persona.patch")
    };
    let is_known_tool = |t: &str| super::tools::NAMES.iter().any(|(n, _)| *n == t);

    let mut hoisted_tool_defs = serde_json::Map::new();
    let typed_active_ops = if ctx.active && ctx.accepted {
        let filtered_tools: Vec<String> = dedup_strings(
            &ctx.available_tools
                .iter()
                .filter(|t| is_known_tool(t.as_str()) && !excluded_active_tool(t.as_str()))
                .cloned()
                .collect::<Vec<_>>(),
        );
        if !filtered_tools.is_empty() {
            let (typed_tools, secondary_tools): (Vec<String>, Vec<String>) =
                if ctx.context_recovery {
                    filtered_tools.into_iter().partition(|t| {
                        RECOVERY_TYPED_OPERATION_TOOLS.contains(&t.as_str())
                    })
                } else if filtered_tools.len() <= 14 {
                    (filtered_tools, Vec::new())
                } else {
                    filtered_tools.into_iter().partition(|t| {
                        PRIMARY_TYPED_OPERATION_TOOLS.contains(&t.as_str())
                            || !BACKGROUND_STICKY_TOOLS.contains(&t.as_str())
                    })
                };
            let (mut branches, cached_defs) = if typed_tools.is_empty() {
                (Vec::new(), serde_json::Map::new())
            } else {
                cached_typed_tool_operation_branches(&typed_tools, defs_key)
            };
            hoisted_tool_defs = cached_defs;
            if !secondary_tools.is_empty() {
                let tool_constraint = if secondary_tools.len() == 1 {
                    json!({"const": secondary_tools[0]})
                } else {
                    json!({"type": "string", "enum": secondary_tools})
                };
                branches.push(json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["tool", "id", "input"],
                    "properties": {
                        "tool": tool_constraint,
                        "id": {"type": "string", "minLength": 1},
                        "input": {"type": "object"}
                    }
                }));
            }
            (!branches.is_empty()).then_some(branches)
        } else {
            None
        }
    } else {
        None
    };

    if let Some(defs_map) = schema.get_mut(defs_key).and_then(Value::as_object_mut) {
        for (k, v) in hoisted_tool_defs {
            defs_map.insert(k, v);
        }
        if let Some(op_def) = defs_map.get_mut("Operation") {
            if ctx.active && !ctx.accepted {
                // Before accepting an invitation, operations.rs rejects ordinary work tools
                // (web.search, workspace.write, command.local, etc.). Present peer.respond
                // (accept: true or false) directly so small local models respond to their
                // invitation cleanly on Turn 1 instead of looping on asset.search/tools.search.
                *op_def = json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["tool", "id", "input"],
                    "properties": {
                        "tool": {"const": "peer.respond"},
                        "id": {"type": "string", "minLength": 1},
                        "input": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["accept", "commitment", "reason"],
                            "properties": {
                                "accept": {"type": "boolean"},
                                "commitment": {"type": "string", "minLength": 1},
                                "reason": {"type": "string", "minLength": 1}
                            }
                        }
                    }
                });
            } else if let Some(branches) = typed_active_ops {
                // Generically derive strict typed tool input schemas from `tools::describe`
                // for every active tool so any local LLM is grammar-constrained to valid fields.
                *op_def = if branches.len() == 1 {
                    branches.into_iter().next().unwrap()
                } else {
                    json!({"oneOf": branches})
                };
            } else if let Some(op_props) = op_def
                .get_mut("properties")
                .and_then(Value::as_object_mut)
            {
                op_props.insert("id".into(), json!({"type": "string", "minLength": 1}));
                op_props.insert("input".into(), json!({"type": "object"}));
                if ctx.active {
                    op_props.insert("tool".into(), json!({"type": "string", "minLength": 1}));
                }
            }
        }
    }

    let no_change_schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["kind", "reason"],
        "properties": {
            "kind": {"const": "no_change"},
            "reason": {"type": "string", "minLength": 1}
        }
    });
    let preserve_model_schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["kind"],
        "properties": {
            "kind": {"const": "preserve"}
        }
    });

    // Separate asset_maintenance inline from persona_maintenance so changes to one
    // never clobber the other.
    if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
        if !ctx.active || !ctx.accepted {
            props.insert("asset_maintenance".into(), no_change_schema.clone());
        } else {
            props.insert(
                "asset_maintenance".into(),
                json!({
                    "oneOf": [
                        no_change_schema.clone(),
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["kind", "reason"],
                            "properties": {
                                "kind": {"const": "defer"},
                                "reason": {"type": "string", "minLength": 1}
                            }
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["kind", "operations", "reason"],
                            "properties": {
                                "kind": {"const": "change"},
                                "operations": {
                                    "type": "array",
                                    "minItems": 1,
                                    "maxItems": 6,
                                    "items": {"type": "string", "minLength": 1}
                                },
                                "reason": {"type": "string", "minLength": 1}
                            }
                        }
                    ]
                }),
            );
        }
    }

    if !ctx.active {
        let is_bootstrap_ref = |r: &String| {
            r.starts_with("persona:")
                || r.starts_with("candidate:")
                || r.starts_with("object:")
        };
        let mut init_refs: Vec<String> = evidence_refs
            .iter()
            .filter(|r| is_bootstrap_ref(r))
            .cloned()
            .collect();
        if init_refs.is_empty() {
            init_refs = readable_refs
                .iter()
                .filter(|r| is_bootstrap_ref(r))
                .cloned()
                .collect();
        }
        let bootstrap_context_refs: Vec<String> = {
            let from_readable: Vec<String> = readable_refs
                .iter()
                .filter(|r| is_bootstrap_ref(r))
                .cloned()
                .collect();
            if from_readable.is_empty() {
                init_refs.clone()
            } else {
                from_readable
            }
        };
        let has_candidate = !candidate_refs.is_empty();

        // Remove active-only optional fields on bootstrap so the GBNF grammar
        // stays small (~3-4 KB) and fast to compile.
        if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
            for field in [
                "character_stance",
                "work_choice",
                "behavior",
                "considered_experience",
                "examining",
                "reply_to",
            ] {
                props.remove(field);
            }
            if !has_candidate {
                // Turn 1 of bootstrap: no candidate exists yet, so persona.initialize is required.
                props.insert(
                    "operations".into(),
                    json!({
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 1,
                        "items": {"$ref": format!("#/{defs_key}/Operation")}
                    }),
                );
                props.insert("next_model".into(), preserve_model_schema.clone());
                props.insert(
                    "persona_maintenance".into(),
                    json!({
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["kind", "operations", "reason"],
                        "properties": {
                            "kind": {"const": "change"},
                            "operations": {
                                "type": "array",
                                "minItems": 1,
                                "maxItems": 1,
                                "items": {"const": "init-character"}
                            },
                            "reason": {"type": "string", "minLength": 1}
                        }
                    }),
                );
            } else {
                // Turn 2+ of bootstrap: candidate exists; allow operation-free activation or refinement.
                props.insert(
                    "operations".into(),
                    json!({
                        "type": "array",
                        "minItems": 0,
                        "maxItems": 1,
                        "items": {"$ref": format!("#/{defs_key}/Operation")}
                    }),
                );
                props.insert(
                    "persona_maintenance".into(),
                    json!({"$ref": format!("#/{defs_key}/Maintenance")}),
                );
            }
        }
        if let Some(ctx_choice) = schema
            .get_mut(defs_key)
            .and_then(|d| d.get_mut("ContextChoice"))
            .and_then(Value::as_object_mut)
        {
            if let Some(props) = ctx_choice.get_mut("properties").and_then(Value::as_object_mut) {
                props.remove("appraisal");
                props.insert(
                    "tools".into(),
                    json!({
                        "type": "array",
                        "maxItems": 4,
                        "items": {"type": "string", "enum": ["persona.initialize", "persona.read", "tools.search", "tools.describe", "asset.read"]}
                    }),
                );
                if bootstrap_context_refs.is_empty() {
                    props.insert("references".into(), json!({"type": "array", "maxItems": 0}));
                } else {
                    props.insert(
                        "references".into(),
                        json!({
                            "type": "array",
                            "maxItems": bootstrap_context_refs.len().min(4),
                            "items": {"type": "string", "enum": bootstrap_context_refs}
                        }),
                    );
                }
            }
            if let Some(req) = ctx_choice.get_mut("required").and_then(Value::as_array_mut) {
                req.retain(|v| v.as_str() != Some("appraisal"));
            }
        }
        if let Some(cont) = schema
            .get_mut(defs_key)
            .and_then(|d| d.get_mut("Continuation"))
            .and_then(Value::as_object_mut)
        {
            for branch_key in ["oneOf", "anyOf"] {
                if let Some(variants) = cont.get_mut(branch_key).and_then(Value::as_array_mut) {
                    for variant in variants.iter_mut() {
                        let is_ready = variant_kind_is(variant, "ready");
                        let is_wait = variant_kind_is(variant, "wait");
                        let is_stop = variant_kind_is(variant, "stop");
                        if let Some(props) = variant
                            .get_mut("properties")
                            .and_then(Value::as_object_mut)
                        {
                            if is_ready {
                                props.insert(
                                    "purpose".into(),
                                    json!({"type": "string", "minLength": 1}),
                                );
                            } else if is_stop {
                                props.insert(
                                    "reason".into(),
                                    json!({"type": "string", "minLength": 1}),
                                );
                            } else if is_wait {
                                props.insert(
                                    "reason".into(),
                                    json!({"type": "string", "minLength": 1}),
                                );
                                props.insert(
                                    "wake_at_unix".into(),
                                    json!({
                                        "anyOf": [
                                            {"type": "null"},
                                            {
                                                "type": "integer",
                                                "minimum": STATIC_UNIX_SECONDS_MIN,
                                                "maximum": STATIC_UNIX_SECONDS_MAX
                                            }
                                        ]
                                    }),
                                );
                                props.remove("on_peer_settled");
                                props.remove("on_peer_publication");
                            }
                        }
                    }
                }
            }
        }
        if let Some(op_def) = schema
            .get_mut(defs_key)
            .and_then(Value::as_object_mut)
            .and_then(|d| d.get_mut("Operation"))
        {
            let persona_schema = if ctx.actor.is_empty() {
                json!({"type": "string", "minLength": 1})
            } else {
                json!({"const": ctx.actor})
            };
            let contract_schema = if ctx.contract_digest.is_empty() {
                json!({"type": "string", "minLength": 1})
            } else {
                json!({"const": ctx.contract_digest})
            };
            let bias_s = json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["bias", "value"],
                "properties": {
                    "bias": {"type": "string", "enum": out_axes},
                    "value": {"type": "number"}
                }
            });
            let direct_s = json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["output", "input", "value"],
                "properties": {
                    "output": {"type": "string", "enum": out_axes},
                    "input": {"type": "string", "enum": in_axes},
                    "value": {"type": "number"}
                }
            });
            let h_in_s = json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["hidden_unit", "input", "value"],
                "properties": {
                    "hidden_unit": {"const": 0},
                    "input": {"type": "string", "enum": in_axes},
                    "value": {"type": "number"}
                }
            });
            let h_bias_s = json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["hidden_bias", "value"],
                "properties": {
                    "hidden_bias": {"const": 0},
                    "value": {"type": "number"}
                }
            });
            let h_out_s = json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["output", "hidden_unit", "value"],
                "properties": {
                    "output": {"type": "string", "enum": out_axes},
                    "hidden_unit": {"const": 0},
                    "value": {"type": "number"}
                }
            });
            let pkg_evidence = if init_refs.is_empty() {
                json!({"type": "array", "maxItems": 0})
            } else {
                json!({
                    "type": "array",
                    "minItems": 1,
                    "maxItems": init_refs.len().min(2),
                    "items": {"type": "string", "enum": init_refs}
                })
            };
            let init_op = json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["id", "tool", "input"],
                "properties": {
                    "id": {"const": "init-character"},
                    "tool": {"const": "persona.initialize"},
                    "input": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["package", "named_parameters"],
                        "properties": {
                            "package": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": [
                                    "version",
                                    "persona",
                                    "contract",
                                    "predecessor",
                                    "hidden_units",
                                    "intent",
                                    "evidence"
                                ],
                                "properties": {
                                    "version": {"const": 1},
                                    "persona": persona_schema,
                                    "contract": contract_schema,
                                    "predecessor": {"type": "null"},
                                    "hidden_units": {"const": 1},
                                    "intent": {"type": "string", "minLength": 1},
                                    "evidence": pkg_evidence
                                }
                            },
                            "named_parameters": {
                                "type": "array",
                                "prefixItems": [
                                    bias_s, bias_s, bias_s, bias_s, bias_s, bias_s,
                                    direct_s, direct_s, direct_s, direct_s,
                                    h_in_s, h_in_s, h_bias_s, h_out_s, h_out_s
                                ],
                                "minItems": 15,
                                "maxItems": 15
                            }
                        }
                    }
                }
            });
            *op_def = init_op;
        }
    } else {
        // Active-model turn constraints for small/medium local LLMs.
        let all_tool_names: Vec<&str> = super::tools::NAMES
            .iter()
            .map(|(n, _)| *n)
            .filter(|n| !excluded_active_tool(n))
            .collect();
        let can_activate = ctx.accepted
            && !ctx.context_recovery
            && !activatable_candidates.is_empty()
            && ctx.active_model.is_some();
        let can_rollback = ctx.accepted
            && !ctx.context_recovery
            && !rollback_ancestors.is_empty()
            && !exp_refs.is_empty()
            && ctx.active_model.is_some();
        let can_switch_model = can_activate || can_rollback;
        let can_trial = ctx.accepted
            && !ctx.context_recovery
            && !observed_call_refs.is_empty()
            && ctx.active_model.is_some();
        let has_behavior_outcomes = ctx.accepted && !ctx.context_recovery && !action_outcome_refs.is_empty();
        let has_examining = !ctx.context_recovery && !examinable_dev_refs.is_empty();

        // Register helper defs used by Trial, behavior, and examining (pruned if unused).
        if let Some(defs) = schema.get_mut(defs_key).and_then(Value::as_object_mut) {
            if can_trial {
                defs.insert("NamedEdit".into(), named_edit_schema(&in_axes, &out_axes));
            }
            if has_behavior_outcomes || has_examining {
                defs.insert("PracticeAction".into(), practice_action_schema());
            }
            if has_behavior_outcomes {
                let plan_base = if observed_dev_refs.is_empty() {
                    json!({"type": "null"})
                } else {
                    json!({"anyOf": [{"type": "null"}, {"type": "string", "enum": observed_dev_refs}]})
                };
                defs.insert(
                    "BehaviorPlan".into(),
                    json!({
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["outcome", "when", "approach", "alternative", "watch_for"],
                        "properties": {
                            "outcome": {"type": "string", "enum": action_outcome_refs},
                            "when": {"type": "string", "minLength": 1},
                            "approach": {"type": "string", "minLength": 1},
                            "alternative": {"type": "string", "minLength": 1},
                            "watch_for": {"type": "string", "minLength": 1},
                            "preserve": {"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]},
                            "base": plan_base
                        }
                    }),
                );
            }
        }

        if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
            // work_choice
            if !ctx.work_choice_available || work_choice_basis_refs.is_empty() {
                props.remove("work_choice");
            } else {
                props.insert(
                    "work_choice".into(),
                    json!({
                        "anyOf": [
                            {"type": "null"},
                            {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["open_result", "basis", "independent"],
                                "properties": {
                                    "open_result": {"type": "string", "minLength": 1},
                                    "basis": {"type": "string", "enum": work_choice_basis_refs},
                                    "independent": {
                                        "oneOf": [
                                            {
                                                "type": "object",
                                                "additionalProperties": false,
                                                "required": ["kind", "action"],
                                                "properties": {
                                                    "kind": {"const": "pursue"},
                                                    "action": {"type": "string", "minLength": 1}
                                                }
                                            },
                                            {
                                                "type": "object",
                                                "additionalProperties": false,
                                                "required": ["kind", "action", "reason"],
                                                "properties": {
                                                    "kind": {"const": "defer"},
                                                    "action": {"type": "string", "minLength": 1},
                                                    "reason": {"type": "string", "minLength": 1}
                                                }
                                            },
                                            {
                                                "type": "object",
                                                "additionalProperties": false,
                                                "required": ["kind", "reason"],
                                                "properties": {
                                                    "kind": {"const": "none_identified"},
                                                    "reason": {"type": "string", "minLength": 1}
                                                }
                                            }
                                        ]
                                    }
                                }
                            }
                        ]
                    }),
                );
            }

            // behavior
            if ctx.context_recovery || !ctx.accepted {
                props.remove("behavior");
            } else {
                let mut behavior_any = vec![
                    json!({"type": "null"}),
                    json!({
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["kind", "reason"],
                        "properties": {
                            "kind": {"const": "local"},
                            "reason": {"type": "string", "minLength": 1}
                        }
                    }),
                    json!({
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["kind", "reason"],
                        "properties": {
                            "kind": {"const": "undecided"},
                            "reason": {"type": "string", "minLength": 1}
                        }
                    }),
                ];
                if has_behavior_outcomes {
                    behavior_any.push(json!({
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["kind", "plan"],
                        "properties": {
                            "kind": {"const": "next_time"},
                            "plan": {"$ref": format!("#/{defs_key}/BehaviorPlan")}
                        }
                    }));
                    behavior_any.push(json!({
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["kind", "plan", "action"],
                        "properties": {
                            "kind": {"const": "practice"},
                            "plan": {"$ref": format!("#/{defs_key}/BehaviorPlan")},
                            "action": {"$ref": format!("#/{defs_key}/PracticeAction")}
                        }
                    }));
                }
                props.insert("behavior".into(), json!({"anyOf": behavior_any}));
            }

            // examining
            if !has_examining {
                props.remove("examining");
            } else {
                props.insert(
                    "examining".into(),
                    json!({
                        "type": "array",
                        "maxItems": examinable_dev_refs.len().min(4),
                        "items": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["question", "watch_for"],
                            "properties": {
                                "question": {"type": "string", "enum": examinable_dev_refs},
                                "watch_for": {"type": "string", "minLength": 1},
                                "action": {
                                    "anyOf": [
                                        {"type": "null"},
                                        {"$ref": format!("#/{defs_key}/PracticeAction")}
                                    ]
                                }
                            }
                        }
                    }),
                );
            }

            // next_model
            if !can_switch_model {
                props.insert("next_model".into(), preserve_model_schema.clone());
            } else {
                let mut model_variants = vec![preserve_model_schema.clone()];
                if let Some(active_model) = ctx.active_model {
                    if can_activate {
                        model_variants.push(json!({
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["kind", "candidate", "expected_model", "follow_up", "reason"],
                            "properties": {
                                "kind": {"const": "activate"},
                                "candidate": {"type": "string", "enum": activatable_candidates},
                                "current_development": {"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]},
                                "follow_up": {"type": "string", "minLength": 1},
                                "expected_model": {"const": active_model},
                                "reason": {"type": "string", "minLength": 1}
                            }
                        }));
                    }
                    if can_rollback {
                        model_variants.push(json!({
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["kind", "model", "expected_model", "reason", "evidence"],
                            "properties": {
                                "kind": {"const": "rollback"},
                                "model": {"type": "string", "enum": rollback_ancestors},
                                "expected_model": {"const": active_model},
                                "reason": {"type": "string", "minLength": 1},
                                "evidence": {
                                    "type": "array",
                                    "minItems": 1,
                                    "maxItems": 4,
                                    "items": {"type": "string", "enum": exp_refs}
                                }
                            }
                        }));
                    }
                }
                if model_variants.len() == 1 {
                    props.insert("next_model".into(), model_variants.remove(0));
                } else {
                    props.insert("next_model".into(), json!({"oneOf": model_variants}));
                }
            }

            // persona_maintenance
            if !ctx.accepted {
                props.insert("persona_maintenance".into(), no_change_schema.clone());
            } else {
                let revisit_work = if ctx.work_id.is_empty() {
                    json!({"type": "null"})
                } else {
                    json!({"anyOf": [{"type": "null"}, {"const": ctx.work_id}]})
                };
                let defer_base = if observed_dev_refs.is_empty() {
                    json!({"type": "null"})
                } else {
                    json!({"anyOf": [{"type": "null"}, {"type": "string", "enum": observed_dev_refs}]})
                };
                let mut persona_variants = vec![
                    no_change_schema.clone(),
                    json!({
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["kind", "reason", "revisit"],
                        "properties": {
                            "kind": {"const": "defer"},
                            "reason": {"type": "string", "minLength": 1},
                            "revisit": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["condition"],
                                "properties": {
                                    "condition": {"type": "string", "minLength": 1},
                                    "at_unix": {"anyOf": [{"type": "null"}, {"type": "integer"}]},
                                    "event_kind": {"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]},
                                    "work": revisit_work
                                }
                            },
                            "question": {"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]},
                            "base": defer_base.clone()
                        }
                    }),
                ];
                if ctx.has_persona_maint_tools || can_switch_model {
                    let ops_schema = if !ctx.has_persona_maint_tools {
                        json!({"type": "array", "maxItems": 0})
                    } else if !can_switch_model {
                        json!({
                            "type": "array",
                            "minItems": 1,
                            "maxItems": 6,
                            "items": {"type": "string", "minLength": 1}
                        })
                    } else {
                        json!({
                            "type": "array",
                            "maxItems": 6,
                            "items": {"type": "string", "minLength": 1}
                        })
                    };
                    persona_variants.push(json!({
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["kind", "operations", "reason"],
                        "properties": {
                            "kind": {"const": "change"},
                            "operations": ops_schema,
                            "reason": {"type": "string", "minLength": 1}
                        }
                    }));
                }
                if can_trial {
                    if let Some(active_model) = ctx.active_model {
                        let trial_outcome = if observed_event_refs.is_empty() {
                            json!({"type": "null"})
                        } else {
                            json!({"anyOf": [{"type": "null"}, {"type": "string", "enum": observed_event_refs}]})
                        };
                        let probe_appraisal_schema = if evidence_refs.is_empty() {
                            json!({"type": "null"})
                        } else if ctx.can_reuse_evaluation {
                            // Phase-1 appraisal is already supplied; avoid pulling the
                            // Appraisal/FeatureValue subtree into the Phase-2 grammar just
                            // for Trial's optional probe_appraisal (validated at adoption).
                            json!({"anyOf": [{"type": "null"}, {"type": "object"}]})
                        } else {
                            json!({"anyOf": [{"type": "null"}, {"$ref": format!("#/{defs_key}/Appraisal")}]})
                        };
                        persona_variants.push(json!({
                            "type": "object",
                            "additionalProperties": false,
                            "required": [
                                "kind",
                                "decision",
                                "outcome",
                                "question",
                                "reason",
                                "prediction",
                                "preserve",
                                "alternative_explanation",
                                "expected_model",
                                "edits"
                            ],
                            "properties": {
                                "kind": {"const": "trial"},
                                "decision": {"type": "string", "enum": observed_call_refs},
                                "outcome": trial_outcome,
                                "question": {"type": "string", "minLength": 1},
                                "reason": {"type": "string", "minLength": 1},
                                "prediction": {"type": "string", "minLength": 1},
                                "preserve": {"type": "string", "minLength": 1},
                                "alternative_explanation": {"type": "string", "minLength": 1},
                                "expected_model": {"const": active_model},
                                "hidden_units": {"anyOf": [{"type": "null"}, {"type": "integer", "minimum": 0}]},
                                "edits": {
                                    "type": "array",
                                    "minItems": 1,
                                    "maxItems": 12,
                                    "items": {"$ref": format!("#/{defs_key}/NamedEdit")}
                                },
                                "protect": {
                                    "anyOf": [
                                        {"type": "null"},
                                        {
                                            "type": "object",
                                            "additionalProperties": false,
                                            "required": ["decision", "inclinations"],
                                            "properties": {
                                                "decision": {"type": "string", "enum": observed_call_refs},
                                                "inclinations": {
                                                    "type": "array",
                                                    "minItems": 1,
                                                    "maxItems": 12,
                                                    "items": {"type": "string", "enum": out_axes}
                                                }
                                            }
                                        }
                                    ]
                                },
                                "assess": {"type": "boolean"},
                                "probe_appraisal": probe_appraisal_schema,
                                "base": defer_base,
                                "extra_decisions": {
                                    "type": "array",
                                    "maxItems": 4,
                                    "items": {"type": "string", "enum": observed_call_refs}
                                }
                            }
                        }));
                    }
                }
                props.insert(
                    "persona_maintenance".into(),
                    json!({"oneOf": persona_variants}),
                );
            }

            // reply_to
            if reply_targets.is_empty() {
                props.remove("reply_to");
            } else {
                props.insert(
                    "reply_to".into(),
                    json!({
                        "anyOf": [
                            {"type": "null"},
                            {"type": "string", "enum": reply_targets}
                        ]
                    }),
                );
            }

            // operations
            if !ctx.accepted {
                // On the first active turn while the invitation is pending, require a single
                // peer.respond (accept: true or false) so the persona cleanly accepts/declines
                // and immediately unlocks web/workspace/collaboration tools on the next turn.
                props.insert(
                    "operations".into(),
                    json!({
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 1,
                        "items": {"$ref": format!("#/{defs_key}/Operation")}
                    }),
                );
            } else {
                props.insert(
                    "operations".into(),
                    json!({
                        "type": "array",
                        "maxItems": 6,
                        "items": {"$ref": format!("#/{defs_key}/Operation")}
                    }),
                );
            }

            // considered_experience
            if exp_refs.is_empty() {
                props.insert(
                    "considered_experience".into(),
                    json!({"type": "array", "maxItems": 0}),
                );
            } else {
                props.insert(
                    "considered_experience".into(),
                    json!({
                        "type": "array",
                        "maxItems": 6,
                        "items": {"type": "string", "enum": exp_refs}
                    }),
                );
            }
        }

        // CharacterStance
        if let Some(stance_props) = schema
            .get_mut(defs_key)
            .and_then(|d| d.get_mut("CharacterStance"))
            .and_then(|s| s.get_mut("properties"))
            .and_then(Value::as_object_mut)
        {
            let (leading_enum, leading_max) = if legal_leading_axes.is_empty() {
                (json!(out_axes), out_axes.len().min(3))
            } else {
                (json!(legal_leading_axes), legal_leading_axes.len().min(3))
            };
            stance_props.insert(
                "leading_drives".into(),
                json!({
                    "type": "array",
                    "minItems": 1,
                    "maxItems": leading_max,
                    "items": {"type": "string", "enum": leading_enum}
                }),
            );
            if legal_restrained_axes.is_empty() {
                stance_props.insert(
                    "restrained_axes".into(),
                    json!({"type": "array", "maxItems": 0}),
                );
            } else {
                stance_props.insert(
                    "restrained_axes".into(),
                    json!({
                        "type": "array",
                        "maxItems": legal_restrained_axes.len().min(3),
                        "items": {"type": "string", "enum": legal_restrained_axes}
                    }),
                );
            }
            stance_props.insert(
                "discretionary_effect".into(),
                json!({"type": "string", "minLength": 1}),
            );
        }

        // ContextChoice
        if let Some(ctx_choice) = schema
            .get_mut(defs_key)
            .and_then(|d| d.get_mut("ContextChoice"))
            .and_then(Value::as_object_mut)
        {
            if let Some(props) = ctx_choice.get_mut("properties").and_then(Value::as_object_mut) {
                props.insert(
                    "appraisal".into(),
                    json!({"$ref": format!("#/{defs_key}/AppraisalChoice")}),
                );
                props.insert(
                    "tools".into(),
                    json!({
                        "type": "array",
                        "maxItems": 8,
                        "items": {"type": "string", "enum": all_tool_names}
                    }),
                );
                if readable_refs.is_empty() {
                    props.insert("references".into(), json!({"type": "array", "maxItems": 0}));
                } else {
                    props.insert(
                        "references".into(),
                        json!({
                            "type": "array",
                            "maxItems": readable_refs.len().min(8),
                            "items": {"type": "string", "enum": readable_refs}
                        }),
                    );
                }
            }
            ensure_required(ctx_choice, "appraisal");
        }

        // AppraisalChoice: when Phase-1 already supplied a reusable contextual evaluation
        // (or on pre-acceptance Turn 1), omit inline `evaluate` so `Appraisal`, `FeatureValue`,
        // and `AppraisalReconsideration` are pruned cleanly from `$defs`.
        if let Some(appr) = schema
            .get_mut(defs_key)
            .and_then(|d| d.get_mut("AppraisalChoice"))
        {
            let allow_inline_evaluate =
                ctx.accepted && !ctx.can_reuse_evaluation && !evidence_refs.is_empty();
            let mut collapsed: Option<Value> = None;
            if let Some(appr_obj) = appr.as_object_mut() {
                for branch_key in ["oneOf", "anyOf"] {
                    if let Some(variants) =
                        appr_obj.get_mut(branch_key).and_then(Value::as_array_mut)
                    {
                        variants.retain(|v| {
                            !variant_kind_is(v, "before_action")
                                && (ctx.can_reuse_evaluation || !variant_kind_is(v, "reuse"))
                                && (allow_inline_evaluate || !variant_kind_is(v, "evaluate"))
                        });
                        for variant in variants.iter_mut() {
                            let is_baseline = variant_kind_is(variant, "baseline");
                            let is_evaluate = variant_kind_is(variant, "evaluate");
                            let is_reuse = variant_kind_is(variant, "reuse");
                            if let Some(v_obj) = variant.as_object_mut() {
                                if is_baseline || is_evaluate || is_reuse {
                                    ensure_required(v_obj, "reason");
                                    if let Some(props) = v_obj
                                        .get_mut("properties")
                                        .and_then(Value::as_object_mut)
                                    {
                                        props.insert(
                                            "reason".into(),
                                            json!({"type": "string", "minLength": 1}),
                                        );
                                        if is_reuse {
                                            props.insert(
                                                "evaluation".into(),
                                                json!({"type": "null"}),
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        if variants.len() == 1 {
                            collapsed = variants.pop();
                        }
                    }
                }
            }
            if let Some(single) = collapsed {
                *appr = single;
            }
        }

        // Continuation
        if let Some(cont) = schema
            .get_mut(defs_key)
            .and_then(|d| d.get_mut("Continuation"))
            .and_then(Value::as_object_mut)
        {
            let mut wait_event_tokens: Vec<String> = [
                "user_message",
                "peer_message",
                "delivery",
                "result_delivery",
                "delivery_check",
                "package_review",
                "result_review",
                "request_return",
                "request_status",
                "human_request_progress",
                "asset_feedback",
                "agreement_proposed",
                "agreement_response",
                "handoff_offered",
                "handoff_resolved",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect();
            for r in ctx.open_human_request_refs {
                if !wait_event_tokens.contains(r) {
                    wait_event_tokens.push(r.clone());
                }
            }
            for branch_key in ["oneOf", "anyOf"] {
                if let Some(variants) = cont.get_mut(branch_key).and_then(Value::as_array_mut) {
                    for variant in variants.iter_mut() {
                        let is_ready = variant_kind_is(variant, "ready");
                        let is_wait = variant_kind_is(variant, "wait");
                        let is_stop = variant_kind_is(variant, "stop");
                        if let Some(props) = variant
                            .get_mut("properties")
                            .and_then(Value::as_object_mut)
                        {
                            if is_ready {
                                props.insert(
                                    "purpose".into(),
                                    json!({"type": "string", "minLength": 1}),
                                );
                            } else if is_stop {
                                props.insert(
                                    "reason".into(),
                                    json!({"type": "string", "minLength": 1}),
                                );
                            } else if is_wait {
                                props.insert(
                                    "reason".into(),
                                    json!({"type": "string", "minLength": 1}),
                                );
                                props.insert(
                                    "wake_at_unix".into(),
                                    json!({
                                        "anyOf": [
                                            {"type": "null"},
                                            {
                                                "type": "integer",
                                                "minimum": STATIC_UNIX_SECONDS_MIN,
                                                "maximum": STATIC_UNIX_SECONDS_MAX
                                            }
                                        ]
                                    }),
                                );
                                props.insert(
                                    "on_events".into(),
                                    json!({
                                        "type": "array",
                                        "maxItems": 4,
                                        "items": {"type": "string", "enum": wait_event_tokens}
                                    }),
                                );
                                if eligible_settled_refs.is_empty() {
                                    props.remove("on_peer_settled");
                                } else {
                                    props.insert(
                                        "on_peer_settled".into(),
                                        json!({
                                            "type": "array",
                                            "maxItems": eligible_settled_refs.len().min(6),
                                            "items": {"type": "string", "enum": eligible_settled_refs}
                                        }),
                                    );
                                }
                                if eligible_pub_peers.is_empty() {
                                    props.remove("on_peer_publication");
                                } else {
                                    props.insert(
                                        "on_peer_publication".into(),
                                        json!({
                                            "type": "array",
                                            "maxItems": (eligible_pub_peers.len() * 2).min(6),
                                            "items": {
                                                "type": "object",
                                                "additionalProperties": false,
                                                "required": ["kind", "peer"],
                                                "properties": {
                                                    "peer": {"type": "string", "enum": eligible_pub_peers},
                                                    "kind": {"type": "string", "enum": ["delivery", "package_review"]}
                                                }
                                            }
                                        }),
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // On bootstrap Turn 2+ (a candidate already exists), split the root into the exact
    // two legal combinations so small local models never mix activation with operations
    // or wrong persona_maintenance:
    //   Branch A: operation-free activation (operations:[], next_model:activate, persona_maintenance:{change,[]})
    //   Branch B: refined initialization (operations:[init-character], next_model:preserve, persona_maintenance:{change,["init-character"]})
    if !ctx.active && !candidate_refs.is_empty() {
        let mut activate_branch = schema.clone();
        let mut refine_branch = schema.clone();
        if let Some(obj) = activate_branch.as_object_mut() {
            obj.remove(defs_key);
        }
        if let Some(obj) = refine_branch.as_object_mut() {
            obj.remove(defs_key);
        }
        if let Some(props) = activate_branch.get_mut("properties").and_then(Value::as_object_mut) {
            props.insert("operations".into(), json!({"type": "array", "maxItems": 0}));
            props.insert(
                "next_model".into(),
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["kind", "candidate", "expected_model", "reason"],
                    "properties": {
                        "kind": {"const": "activate"},
                        "candidate": {"type": "string", "enum": candidate_refs},
                        "expected_model": {"type": "null"},
                        "reason": {"type": "string", "minLength": 1}
                    }
                }),
            );
            props.insert(
                "persona_maintenance".into(),
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["kind", "operations", "reason"],
                    "properties": {
                        "kind": {"const": "change"},
                        "operations": {"type": "array", "maxItems": 0},
                        "reason": {"type": "string", "minLength": 1}
                    }
                }),
            );
        }
        if let Some(props) = refine_branch.get_mut("properties").and_then(Value::as_object_mut) {
            props.insert(
                "operations".into(),
                json!({
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 1,
                    "items": {"$ref": format!("#/{defs_key}/Operation")}
                }),
            );
            props.insert("next_model".into(), preserve_model_schema);
            props.insert(
                "persona_maintenance".into(),
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["kind", "operations", "reason"],
                    "properties": {
                        "kind": {"const": "change"},
                        "operations": {
                            "type": "array",
                            "minItems": 1,
                            "maxItems": 1,
                            "items": {"const": "init-character"}
                        },
                        "reason": {"type": "string", "minLength": 1}
                    }
                }),
            );
        }
        let defs = schema.get(defs_key).cloned().unwrap_or_else(|| json!({}));
        let mut combined = if candidate_refs.len() >= 2 {
            // Persona has already authored and refined at least two candidates;
            // guide it to activate its preferred candidate cleanly.
            activate_branch
        } else {
            json!({
                "oneOf": [activate_branch, refine_branch]
            })
        };
        if let Some(obj) = combined.as_object_mut() {
            obj.insert(defs_key.to_owned(), defs);
        }
        schema = combined;
    }

    prune_unreachable_defs(&mut schema, defs_key);
    schema
}

/// Preserve duplicate-key rejection and identify the failing decision field.
/// Live adoption and recovery must interpret the same retained bytes identically.
pub fn parse_decision(bytes: &[u8]) -> super::Result<DecisionV4> {
    let value = crate::files::parse_json_unique(bytes)
        .map_err(|error| super::failure(format!("invalid JSON: {error:?}")))?;
    serde_path_to_error::deserialize(value).map_err(|error| {
        super::failure(format!(
            "Invalid decision at {}: {}",
            error.path(),
            error.inner()
        ))
    })
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkJudgment {
    pub status: Judgment,
    pub reason: String,
    /// Exact retained handles (kind:id@revision or object:digest) supporting this judgment.
    pub evidence: Vec<String>,
    /// Actual outstanding work items.
    pub remaining: Vec<String>,
}
/// Disposition of independent work when work_choice_on_wait is present.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkChoice {
    /// Open or resolved part of original_need.
    pub open_result: String,
    /// Exact colon-delimited handle supplied as an observation in this input.
    pub basis: String,
    /// Choice about independent work on that result.
    pub independent: IndependentWork,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum IndependentWork {
    /// Independent next step to take (stay ready).
    Pursue { action: String },
    /// Specific avenue deferred for now.
    Defer { action: String, reason: String },
    /// No worthwhile independent step identified now.
    NoneIdentified { reason: String },
}

/// Progress judgment against the current brief.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Judgment {
    Ongoing,
    Blocked,
    Partial,
    IndividualSufficient,
    SharedSufficient,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Maintenance {
    NoChange {
        reason: String,
    },
    Change {
        /// Local operation IDs from this response ([] for operation-free next_model activation/rollback).
        operations: Vec<String>,
        reason: String,
    },
    Defer {
        reason: String,
        /// Condition under which to reconsider a character deferral.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        revisit: Option<super::development::Revisit>,
        /// Behavioral question in your own words.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        question: Option<String>,
        /// Exact development:id@revision when revisiting an existing question.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
    },
}
/// Ordinary maintenance or a personal trial hypothesis.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum PersonalMaintenance {
    Ordinary(Maintenance),
    Trial(Box<super::development::trial::Disposition>),
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum NextModel {
    Preserve,
    /// Exact observed candidate handle.
    Activate {
        candidate: String,
        /// Observed development revision reconsidered when judging this candidate.
        #[serde(default)]
        current_development: Option<String>,
        /// What to observe after adopting a developmental revision.
        #[serde(default)]
        follow_up: Option<String>,
        /// Null on initial activation, or exact current identity.active_model digest when replacing.
        expected_model: Option<String>,
        reason: String,
    },
    Rollback {
        model: String,
        expected_model: String,
        reason: String,
        evidence: Vec<String>,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContextChoice {
    /// Active-character appraisal posture: baseline, evaluate, before_action, or reuse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appraisal: Option<AppraisalChoice>,
    /// Complete resource selection for the next decision ([] clears).
    pub references: Vec<ContextResource>,
    /// Complete selection of extra tool schemas for the next decision.
    pub tools: Vec<String>,
    /// Handoff note replacing the previous note ("" clears).
    pub working_note: String,
    /// Optional rationale for this context selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AppraisalChoice {
    /// Use baseline (all-unknown) situational inputs for the next decision.
    Baseline { #[serde(default)] #[schemars(required)] reason: String },
    Evaluate { appraisal: Appraisal, reason: String },
    /// Pause with no operations/reply to receive inclinations before deciding.
    BeforeAction {
        appraisal: Appraisal,
        #[serde(default)]
        alternatives: Vec<Alternative>,
        reason: String,
    },
    /// Reuse the supplied current contextual evaluation (omit evaluation or set null).
    Reuse {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        evaluation: Option<String>,
        reason: String,
    },
}

/// Plain text uses the common situation. A conditional appraisal has its own
/// evidence and unknowns; it neither replaces current affect nor scores success.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
pub enum Alternative {
    Plain(String),
    Scoped { action: String, appraisal: Appraisal },
}
impl Alternative {
    pub fn action(&self) -> &str {
        match self { Self::Plain(text) | Self::Scoped { action: text, .. } => text }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppraisalUse {
    pub evaluation: String,
    pub model: String,
    pub work_version: String,
    pub decision: String,
    pub reason: String,
    /// Mutable editions behind route-only forecasts at a pause. They must still
    /// match for the fresh comparison; ordinary reuse selects the common appraisal alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub route_dependencies: Vec<String>,
}

/// A whole exact resource, or an explicit byte excerpt of retained UTF-8 data.
/// Selection changes supplied context only; the complete resource remains stored.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
pub enum ContextResource {
    Full(String),
    /// Your exact earlier decision (or this_decision) and an event you explicitly considered there.
    Considered { reference: String, considered: String },
    Excerpt {
        reference: String,
        start: usize,
        end: usize,
    },
}
impl ContextResource {
    pub fn reference(&self) -> &str {
        match self {
            Self::Full(reference) | Self::Considered { reference, .. } | Self::Excerpt { reference, .. } => reference,
        }
    }
    pub fn range(&self) -> (Option<usize>, Option<usize>) {
        match self {
            Self::Full(_) | Self::Considered { .. } => (None, None),
            Self::Excerpt { start, end, .. } => (Some(*start), Some(*end)),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PeerPublication {
    /// Exact persona ID from this activity's participants (not a display name or participation revision).
    pub peer: String,
    pub kind: PublicationKind,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PublicationKind {
    Delivery,
    PackageReview,
}

impl PublicationKind {
    /// The room notice, not the addressed copy, full edition, or its files.
    pub(super) fn notice(self, reference: &str, record: &Value) -> Value {
        match self {
            Self::Delivery => json!({"reference":reference,"title":record["title"],"scope":record["scope"]}),
            Self::PackageReview => json!({"reference":reference,"criterion":record["criterion"],"verdict":record["verdict"]}),
        }
    }

    pub(super) fn event(self) -> &'static str {
        match self {
            Self::Delivery => "delivery",
            Self::PackageReview => "package_review",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Continuation {
    /// Immediately run your next autonomous turn; never use when waiting for a human reply.
    Ready {
        purpose: String,
    },
    /// Pause until a chosen event, peer trigger, or future Unix-second wake_at_unix.
    Wait {
        reason: String,
        wake_at_unix: Option<i64>,
        /// Event kinds or open human_request handles that wake this wait (empty = any arrival).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        on_events: Vec<String>,
        /// Exact active peer participation references whose wait/stop wakes you.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        on_peer_settled: Vec<String>,
        /// Wake on a specific accepted peer's new delivery or package_review publication.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        on_peer_publication: Vec<PeerPublication>,
    },
    /// Conclude participation when no further contribution is warranted now.
    Stop {
        reason: String,
    },
}

/// Operation inputs are validated strictly at adoption.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Operation {
    pub id: String,
    pub tool: String,
    #[schemars(with = "serde_json_raw::Value")]
    pub input: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InitializeModel {
    pub package: ModelPackage,
    /// Named-axis parameters merged into package.parameters (bias, output<-input, hidden_unit<-input, hidden_bias, output<-hidden_unit).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub named_parameters: Vec<crate::persona_model::Edit>,
}
impl InitializeModel {
    /// Resolve any readable `named_parameters` alongside raw `package.parameters`
    /// into one canonical, validated `ModelPackage`.
    pub fn resolve_package(
        &self,
        contract: &crate::persona_model::FeatureContract,
    ) -> crate::persona_model::Result<ModelPackage> {
        let mut package = self.package.clone();
        if !self.named_parameters.is_empty() {
            let mut seen: std::collections::BTreeSet<_> = package
                .parameters
                .iter()
                .map(|p| (p.tensor, p.row, p.column))
                .collect();
            for edit in &self.named_parameters {
                let resolved = edit.resolve(contract)?;
                if !resolved.value.is_finite()
                    || resolved.expected.is_some_and(|v| !v.is_finite())
                {
                    return Err("nonfinite value in named_parameters".into());
                }
                let key = (resolved.tensor, resolved.row, resolved.column);
                if !seen.insert(key) {
                    return Err(format!("duplicate parameter coordinate {key:?} in persona.initialize"));
                }
                package.parameters.push(crate::persona_model::Parameter {
                    tensor: resolved.tensor,
                    row: resolved.row,
                    column: resolved.column,
                    value: resolved.value,
                });
            }
        }
        // Validate raw coordinates and uniqueness BEFORE stripping zeros so out-of-bounds
        // or duplicate zero-valued parameters are cleanly rejected rather than silently dropped.
        package.validate(contract)?;
        package.canonicalize();
        Ok(package)
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PatchModel {
    /// Exact owned development question connecting the edit and the observed experience.
    #[serde(default)]
    pub development: Option<String>,
    pub patch: ParameterPatch,
    pub probes: Vec<Appraisal>,
}
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EvaluateModel {
    pub appraisal: Appraisal,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Persona {
    pub id: String,
    pub label: String,
    pub seed: String,
    pub seed_author: String,
    pub model: Option<String>,
    pub epoch: u64,
    pub lifecycle: String,
    pub provider: crate::provider::DirectSettings,
}
/// Scheduling authority from an operator, not a new choice by the persona.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingResume {
    pub requested_by: String,
    pub event: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Participation {
    pub persona: String,
    pub work: String,
    pub accepted: bool,
    pub declined: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub departure: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_by_activity: Option<String>,
    pub continuation: Continuation,
    /// Edition watermarks for the peer outside steps in this wait, separate from the inbox cursor.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub peer_request_cursors: std::collections::BTreeMap<String, i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_resume: Option<PendingResume>,
    pub cursor: i64,
    pub turn: u64,
    pub context: Vec<ContextResource>,
    pub tools: Vec<String>,
    pub last_judgment: Option<WorkJudgment>,
    pub last_evaluation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appraisal_use: Option<AppraisalUse>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Work {
    pub id: String,
    #[serde(default)]
    pub kind: ActivityKind,
    pub original_need: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_edition: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub materials: Vec<super::input_files::Material>,
    pub requester: String,
    pub phase: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_dissolution: Option<String>,
    pub amendments: Vec<Value>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    #[default]
    Task,
    Social,
}

impl ActivityKind {
    pub(super) fn founding_invitation(self) -> &'static str {
        match self {
            Self::Task => "Choose whether and how to contribute to this need",
            Self::Social => "An open social invitation. Choose whether to join, what to discuss and when to leave",
        }
    }
}
