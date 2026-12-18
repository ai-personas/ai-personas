use crate::persona_model::{Appraisal, FeatureContract, ModelPackage, ParameterPatch};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

/// Canonical 5+1 Bench Check Envelope in causal schema order:
/// `version -> invocation -> work -> operations -> maintenance -> next_model -> next_context -> continuation -> reply -> reply_to`.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DecisionV4 {
    /// Must be 4 (ModelPackage uses version 1).
    #[schemars(range(min = 4, max = 4))]
    pub version: u8,
    /// Copy the current snapshot's top-level invocation.
    pub invocation: String,
    pub work: WorkJudgment,
    #[serde(default)]
    pub operations: Vec<Operation>,
    pub maintenance: MaintenanceSlot,
    pub next_model: NextModel,
    pub next_context: NextContext,
    pub continuation: Continuation,
    /// User/requester message in your own voice (never echo a peer's message), or null when acting without a redundant user message.
    #[serde(default)]
    pub reply: Option<String>,
    /// Exact reply handle for `reply`; null or omitted when `reply` is null/empty.
    #[serde(default)]
    pub reply_to: Option<String>,
}

/// Canonical prompt/cloud DecisionV4 schema.
pub(super) fn decision_schema(active: bool) -> super::Result<Value> {
    let mut schema = serde_json::to_value(schemars::schema_for!(DecisionV4))?;
    if let Some(obj) = schema.as_object_mut() {
        obj.remove("$schema");
        obj.remove("title");
    }
    if !active {
        let defs_key = if schema.get("$defs").is_some() {
            "$defs"
        } else {
            "definitions"
        };
        if let Some(props) = schema
            .get_mut(defs_key)
            .and_then(|d| d.get_mut("NextContext"))
            .and_then(|c| c.get_mut("properties"))
            .and_then(Value::as_object_mut)
        {
            props.insert(
                "appraisal".into(),
                json!({
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["kind"],
                    "properties": {
                        "kind": {"const": "keep"}
                    }
                }),
            );
        }
        prune_unreachable_defs(&mut schema, defs_key);
    }
    Ok(schema)
}

fn strip_gbnf_annotations(value: &mut Value) {
    match value {
        Value::Object(map) => {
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

fn collect_local_ref_names(value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            if let Some(target) = map.get("$ref").and_then(Value::as_str) {
                for base in ["#/$defs/", "#/definitions/"] {
                    if let Some(name) = target.strip_prefix(base) {
                        out.insert(name.to_owned());
                        break;
                    }
                }
            }
            for (k, v) in map {
                if k != "$defs" && k != "definitions" {
                    collect_local_ref_names(v, out);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_local_ref_names(item, out);
            }
        }
        _ => {}
    }
}

fn rewrite_tool_schema_refs_map(
    value: &mut Value,
    defs_key: &str,
    remap: &BTreeMap<String, String>,
) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(r)) = map.get_mut("$ref") {
                let replacement = ["#/$defs/", "#/definitions/"].into_iter().find_map(|base| {
                    let name = r.strip_prefix(base)?;
                    let mapped = remap.get(name)?;
                    Some(format!("#/{defs_key}/{mapped}"))
                });
                if let Some(next_ref) = replacement {
                    *r = next_ref;
                }
            }
            for child in map.values_mut() {
                rewrite_tool_schema_refs_map(child, defs_key, remap);
            }
        }
        Value::Array(items) => {
            for item in items {
                rewrite_tool_schema_refs_map(item, defs_key, remap);
            }
        }
        _ => {}
    }
}

fn is_reserved_top_level_def(name: &str) -> bool {
    matches!(
        name,
        "Handle"
            | "HandleOrAlias"
            | "PersonaId"
            | "Candidate"
            | "AssetOrAlias"
            | "Sha256"
            | "WorkJudgment"
            | "Operation"
            | "ContextResource"
            | "Revisit"
            | "PersonalMaintenance"
            | "ArchiveMaintenance"
            | "MaintenanceSlot"
            | "NextModel"
            | "PatchNamedEdit"
            | "AppraisalReconsideration"
            | "Appraisal"
            | "AssessProbe"
            | "AppraisalChoice"
            | "NextContext"
            | "Continuation"
            | "NamedEdit"
            | "InitOperation"
            | "BirthMaintenance"
            | "BirthNextContext"
            | "BirthContinuation"
    )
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

fn set_array_items_pattern(obj: &mut Value, field: &str, pattern: &str) {
    if let Some(items) = obj
        .get_mut("properties")
        .and_then(|p| p.get_mut(field))
        .and_then(|f| f.get_mut("items"))
    {
        *items = json!({"type": "string", "pattern": pattern});
    }
}

fn set_array_items_ref(obj: &mut Value, field: &str, ref_path: &str) {
    if let Some(items) = obj
        .get_mut("properties")
        .and_then(|p| p.get_mut(field))
        .and_then(|f| f.get_mut("items"))
    {
        *items = json!({"$ref": ref_path});
    }
}

fn set_array_min_items(obj: &mut Value, field: &str, min_items: usize) {
    if let Some(prop) = obj
        .get_mut("properties")
        .and_then(|p| p.get_mut(field))
        .and_then(Value::as_object_mut)
    {
        prop.insert("minItems".into(), json!(min_items));
    }
}

fn set_array_items_min_length(obj: &mut Value, field: &str, min_len: usize) {
    if let Some(items) = obj
        .get_mut("properties")
        .and_then(|p| p.get_mut(field))
        .and_then(|f| f.get_mut("items"))
        .and_then(Value::as_object_mut)
    {
        items.insert("minLength".into(), json!(min_len));
    }
}

fn set_string_min_length(obj: &mut Value, field: &str, min_len: usize) {
    if let Some(prop) = obj
        .get_mut("properties")
        .and_then(|p| p.get_mut(field))
        .and_then(Value::as_object_mut)
    {
        prop.insert("minLength".into(), json!(min_len));
    }
}

fn set_string_pattern(obj: &mut Value, field: &str, pattern: &str) {
    if let Some(prop) = obj.get_mut("properties").and_then(|p| p.get_mut(field)) {
        *prop = json!({"type": "string", "pattern": pattern});
    }
}

fn set_string_ref(obj: &mut Value, field: &str, ref_path: &str) {
    if let Some(prop) = obj.get_mut("properties").and_then(|p| p.get_mut(field)) {
        *prop = json!({"$ref": ref_path});
    }
}

fn set_string_pattern_with_min_length(
    obj: &mut Value,
    field: &str,
    pattern: &str,
    min_len: usize,
) {
    if let Some(prop) = obj.get_mut("properties").and_then(|p| p.get_mut(field)) {
        *prop = json!({"type": "string", "minLength": min_len, "pattern": pattern});
    }
}

fn set_nullable_string_pattern(obj: &mut Value, field: &str, pattern: &str) {
    if let Some(prop) = obj.get_mut("properties").and_then(|p| p.get_mut(field)) {
        *prop = json!({
            "anyOf": [
                {"type": "null"},
                {"type": "string", "pattern": pattern}
            ]
        });
    }
}

fn set_nullable_ref(obj: &mut Value, field: &str, ref_path: &str) {
    if let Some(prop) = obj.get_mut("properties").and_then(|p| p.get_mut(field)) {
        *prop = json!({
            "anyOf": [
                {"type": "null"},
                {"$ref": ref_path}
            ]
        });
    }
}

fn ensure_required_field(obj: &mut Value, field: &str) {
    let Some(map) = obj.as_object_mut() else {
        return;
    };
    let req = map.entry("required").or_insert_with(|| json!([]));
    if let Some(arr) = req.as_array_mut() {
        if !arr.iter().any(|v| v.as_str() == Some(field)) {
            arr.push(Value::String(field.to_owned()));
        }
    }
}

fn set_resource_sources_ref(inp: &mut Value, ref_path: &str) {
    for defs_key in ["$defs", "definitions"] {
        if let Some(res_def) = inp.get_mut(defs_key).and_then(|d| d.get_mut("Resource")) {
            set_array_items_ref(res_def, "sources", ref_path);
        }
    }
    if let Some(res_prop) = inp
        .get_mut("properties")
        .and_then(|p| p.get_mut("resource"))
    {
        set_array_items_ref(res_prop, "sources", ref_path);
        if let Some(variants) = res_prop.get_mut("anyOf").and_then(Value::as_array_mut) {
            for variant in variants {
                set_array_items_ref(variant, "sources", ref_path);
            }
        }
    }
}

fn set_pegboard_constraints(inp: &mut Value, defs_key: &str) {
    let asset_or_alias_ref = format!("#/{defs_key}/AssetOrAlias");
    for sub_defs_key in ["$defs", "definitions"] {
        if let Some(peg_def) = inp
            .get_mut(sub_defs_key)
            .and_then(|d| d.get_mut("PegboardMeta"))
        {
            set_string_min_length(peg_def, "purpose", 1);
            set_nullable_ref(peg_def, "adapted_from", &asset_or_alias_ref);
        }
    }
    if let Some(peg_prop) = inp
        .get_mut("properties")
        .and_then(|p| p.get_mut("pegboard"))
    {
        set_string_min_length(peg_prop, "purpose", 1);
        set_nullable_ref(peg_prop, "adapted_from", &asset_or_alias_ref);
        if let Some(variants) = peg_prop.get_mut("anyOf").and_then(Value::as_array_mut) {
            for variant in variants {
                set_string_min_length(variant, "purpose", 1);
                set_nullable_ref(variant, "adapted_from", &asset_or_alias_ref);
            }
        }
    }
}

fn apply_hot_tool_regex_constraints(name: &str, defs_key: &str, inp: &mut Value) {
    let handle_or_alias_ref = format!("#/{defs_key}/HandleOrAlias");
    let asset_or_alias_ref = format!("#/{defs_key}/AssetOrAlias");
    let persona_id_ref = format!("#/{defs_key}/PersonaId");
    let candidate_ref = format!("#/{defs_key}/Candidate");
    let sha256_ref = format!("#/{defs_key}/Sha256");
    match name {
        "human.request" => {
            set_array_items_pattern(inp, "deliveries", STATIC_DELIVERY_OR_ALIAS_PATTERN);
            set_array_items_ref(inp, "artifacts", &asset_or_alias_ref);
        }
        "result.deliver" => {
            set_string_min_length(inp, "title", 1);
            set_string_min_length(inp, "supported_use", 1);
            set_array_items_ref(inp, "artifacts", &asset_or_alias_ref);
            set_array_min_items(inp, "artifacts", 1);
            set_array_items_ref(inp, "review_inputs", &handle_or_alias_ref);
            set_array_items_pattern(inp, "reviews", STATIC_PACKAGE_REVIEW_OR_ALIAS_PATTERN);
            set_array_items_ref(inp, "evidence", &handle_or_alias_ref);
        }
        "result.review" => {
            if let Some(subject) = inp
                .get_mut("properties")
                .and_then(|p| p.get_mut("subject"))
            {
                *subject = json!({
                    "oneOf": [
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["delivery"],
                            "properties": {
                                "delivery": {"type": "string", "pattern": STATIC_DELIVERY_OR_ALIAS_PATTERN}
                            }
                        },
                        {
                            "type": "object",
                            "additionalProperties": false,
                            "required": ["artifacts"],
                            "properties": {
                                "artifacts": {
                                    "type": "array",
                                    "minItems": 1,
                                    "items": {"$ref": &asset_or_alias_ref}
                                },
                                "inputs": {
                                    "type": "array",
                                    "items": {"$ref": &handle_or_alias_ref}
                                }
                            }
                        }
                    ]
                });
            }
            set_nullable_string_pattern(inp, "expected_mandate", STATIC_WORK_PATTERN);
            set_array_items_ref(inp, "evidence", &handle_or_alias_ref);
            set_string_min_length(inp, "criterion", 1);
            set_string_min_length(inp, "finding", 1);
        }
        "peer.invite" => {
            set_string_ref(inp, "persona", &persona_id_ref);
            set_string_min_length(inp, "contribution", 1);
        }
        "peer.respond" => {
            set_string_min_length(inp, "reason", 1);
            if let Some(prop) = inp
                .get_mut("properties")
                .and_then(|p| p.get_mut("commitment"))
            {
                *prop = json!({"type": "string"});
            }
            ensure_required_field(inp, "commitment");
        }
        "peer.message" => {
            set_string_pattern_with_min_length(inp, "to", STATIC_MESSAGE_TO_PATTERN, 1);
            set_string_min_length(inp, "text", 1);
            set_array_items_ref(inp, "references", &handle_or_alias_ref);
            set_nullable_string_pattern(inp, "reply_to", STATIC_EXPERIENCE_EVENT_PATTERN);
        }
        "work.leave" => {
            set_string_min_length(inp, "reason", 1);
            set_array_items_min_length(inp, "additional_remaining", 1);
        }
        "work.propose_agreement" => {
            set_string_pattern(inp, "brief", STATIC_WORK_PATTERN);
            set_nullable_string_pattern(inp, "base", STATIC_AGREEMENT_OR_ALIAS_PATTERN);
            set_string_min_length(inp, "title", 1);
            set_string_min_length(inp, "scope", 1);
            set_string_min_length(inp, "terms", 1);
        }
        "work.agreement_position" => {
            set_string_pattern(inp, "agreement", STATIC_AGREEMENT_OR_ALIAS_PATTERN);
            set_nullable_string_pattern(inp, "previous", STATIC_AGREEMENT_POSITION_OR_ALIAS_PATTERN);
            set_string_min_length(inp, "reason", 1);
        }
        "work.handoff" => {
            for branch_key in ["oneOf", "anyOf"] {
                if let Some(branches) = inp.get_mut(branch_key).and_then(Value::as_array_mut) {
                    for branch in branches {
                        set_string_pattern(branch, "outcome", STATIC_OUTCOME_OR_ALIAS_PATTERN);
                        set_string_pattern(branch, "offer", STATIC_HANDOFF_PATTERN);
                        set_string_min_length(branch, "to", 1);
                        set_string_min_length(branch, "reason", 1);
                    }
                }
            }
        }
        "work.commitment" => {
            set_string_min_length(inp, "commitment", 1);
            set_string_min_length(inp, "reason", 1);
        }
        "work.outcome" => {
            set_array_items_ref(inp, "artifacts", &asset_or_alias_ref);
            set_array_items_ref(inp, "evidence", &handle_or_alias_ref);
        }
        "asset.feedback" => {
            if let Some(prop) = inp.get_mut("properties").and_then(|p| p.get_mut("kind")) {
                *prop = json!({"type": "string", "enum": ["warning", "note", "resolved"]});
            }
            set_string_ref(inp, "reference", &asset_or_alias_ref);
            set_array_items_ref(inp, "evidence", &handle_or_alias_ref);
            set_nullable_string_pattern(inp, "reply_to", STATIC_ASSET_FEEDBACK_OR_ALIAS_PATTERN);
            set_string_min_length(inp, "text", 1);
        }
        "asset.save" | "asset.register" => {
            set_nullable_ref(inp, "base", &asset_or_alias_ref);
            set_resource_sources_ref(inp, &handle_or_alias_ref);
            set_pegboard_constraints(inp, defs_key);
        }
        "development.update" => {
            set_nullable_string_pattern(inp, "base", STATIC_DEVELOPMENT_OR_ALIAS_PATTERN);
            set_string_min_length(inp, "question", 1);
            set_string_min_length(inp, "interpretation", 1);
            set_string_min_length(inp, "prediction", 1);
            set_string_min_length(inp, "alternatives", 1);
            set_array_items_pattern(inp, "evidence", STATIC_EXPERIENCE_PATTERN);
            set_array_min_items(inp, "evidence", 1);
            set_array_items_pattern(inp, "contrary_evidence", STATIC_EXPERIENCE_PATTERN);
            set_array_items_min_length(inp, "protected_non_goals", 1);
            for sub_defs_key in ["$defs", "definitions"] {
                if let Some(cr_def) = inp
                    .get_mut(sub_defs_key)
                    .and_then(|d| d.get_mut("CandidateReview"))
                {
                    set_string_ref(cr_def, "candidate", &candidate_ref);
                    set_nullable_string_pattern(cr_def, "assessment", STATIC_ASSESSMENT_PATTERN);
                    set_string_min_length(cr_def, "reason", 1);
                    set_string_min_length(cr_def, "scope", 1);
                }
                if let Some(fu_def) = inp
                    .get_mut(sub_defs_key)
                    .and_then(|d| d.get_mut("FollowUp"))
                {
                    set_string_pattern(fu_def, "character_use", STATIC_CHARACTER_USE_PATTERN);
                    set_string_pattern(fu_def, "outcome", STATIC_EXPERIENCE_PATTERN);
                    set_string_min_length(fu_def, "observed_behavior", 1);
                    set_string_min_length(fu_def, "scope", 1);
                    set_string_min_length(fu_def, "retained_strengths", 1);
                }
            }
        }
        "development.close" => {
            set_string_pattern(inp, "base", STATIC_DEVELOPMENT_OR_ALIAS_PATTERN);
            set_string_min_length(inp, "reason", 1);
            set_array_items_pattern(inp, "evidence", STATIC_EXPERIENCE_PATTERN);
        }
        "workspace.write" | "workspace.edit" => {
            set_nullable_ref(inp, "expected_sha256", &sha256_ref);
        }
        "workspace.find" => {
            set_string_min_length(inp, "query", 1);
        }
        _ => {}
    }
}

fn build_custom_hot_tool_input(name: &str, defs_key: &str) -> Option<Value> {
    match name {
        "persona.patch" => {
            let appraisal_ref = format!("#/{defs_key}/Appraisal");
            let patch_edit_ref = format!("#/{defs_key}/PatchNamedEdit");
            let sha256_ref = format!("#/{defs_key}/Sha256");
            let handle_or_alias_ref = format!("#/{defs_key}/HandleOrAlias");
            Some(json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["development", "patch", "probes"],
                "properties": {
                    "development": {"type": "string", "pattern": STATIC_DEVELOPMENT_OR_ALIAS_PATTERN},
                    "patch": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["expected_model", "edits", "reason", "evidence"],
                        "properties": {
                            "expected_model": {"$ref": &sha256_ref},
                            "hidden_units": {
                                "anyOf": [
                                    {"type": "null"},
                                    {"type": "integer", "minimum": 0, "maximum": 6}
                                ]
                            },
                            "edits": {
                                "type": "array",
                                "minItems": 1,
                                "maxItems": 32,
                                "items": {"$ref": &patch_edit_ref}
                            },
                            "reason": {"type": "string", "minLength": 1},
                            "evidence": {
                                "type": "array",
                                "minItems": 1,
                                "maxItems": 8,
                                "items": {"$ref": &handle_or_alias_ref}
                            }
                        }
                    },
                    "probes": {
                        "type": "array",
                        "minItems": 1,
                        "maxItems": 6,
                        "items": {"$ref": &appraisal_ref}
                    },
                    "non_goals": {
                        "type": "array",
                        "maxItems": 8,
                        "items": {"type": "string", "minLength": 1}
                    }
                }
            }))
        }
        "persona.assess" => {
            let assess_probe_ref = format!("#/{defs_key}/AssessProbe");
            Some(json!({
                "oneOf": [
                    {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["candidate", "probes"],
                        "properties": {
                            "candidate": {"type": "string", "pattern": STATIC_CANDIDATE_OR_ALIAS_PATTERN},
                            "probes": {
                                "type": "array",
                                "minItems": 1,
                                "maxItems": 6,
                                "items": {"$ref": &assess_probe_ref}
                            }
                        }
                    },
                    {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["active_model", "probes"],
                        "properties": {
                            "active_model": {"type": "string", "pattern": STATIC_ACTIVE_MODEL_PATTERN},
                            "control": {
                                "anyOf": [
                                    {"type": "null"},
                                    {"type": "string", "enum": ["omit_inclinations", "own_baseline"]}
                                ]
                            },
                            "probes": {
                                "type": "array",
                                "minItems": 1,
                                "maxItems": 6,
                                "items": {"$ref": &assess_probe_ref}
                            }
                        }
                    }
                ]
            }))
        }
        _ => None,
    }
}

fn apply_post_rewrite_hot_tool_refs(name: &str, defs_key: &str, inp: &mut Value) {
    if name == "development.update" {
        if let Some(revisit) = inp
            .get_mut("properties")
            .and_then(|p| p.get_mut("revisit"))
        {
            *revisit = json!({
                "anyOf": [
                    {"type": "null"},
                    {"$ref": format!("#/{defs_key}/Revisit")}
                ]
            });
        }
    }
}

fn build_one_tool_branch(
    name: &str,
    defs_key: &str,
    hoisted_defs: &mut serde_json::Map<String, Value>,
) -> Value {
    if let Some(custom_inp) = build_custom_hot_tool_input(name, defs_key) {
        return json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "tool", "input"],
            "properties": {
                "id": {"type": "string", "minLength": 1},
                "tool": {"const": name},
                "input": custom_inp
            }
        });
    }
    let mut inp = super::tools::describe_cached_ref(name)
        .ok()
        .and_then(|desc| desc.get("inputs").cloned())
        .unwrap_or_else(|| json!({"type": "object"}));
    strip_gbnf_annotations(&mut inp);
    apply_hot_tool_regex_constraints(name, defs_key, &mut inp);
    let prefix = format!(
        "tool_{}",
        name.chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect::<String>()
    );
    let mut local_defs: BTreeMap<String, Value> = BTreeMap::new();
    if let Some(obj) = inp.as_object_mut() {
        for sub_key in ["$defs", "definitions"] {
            if let Some(Value::Object(sub_defs)) = obj.remove(sub_key) {
                for (k, v) in sub_defs {
                    local_defs.insert(k, v);
                }
            }
        }
    }
    let mut remap: BTreeMap<String, String> = BTreeMap::new();
    let mut pending = local_defs;
    let mut progress = true;
    while !pending.is_empty() && progress {
        progress = false;
        let ready_keys: Vec<String> = pending
            .iter()
            .filter_map(|(k, v)| {
                let mut deps = BTreeSet::new();
                collect_local_ref_names(v, &mut deps);
                let all_resolved = deps
                    .iter()
                    .all(|dep| dep == k || !pending.contains_key(dep));
                all_resolved.then(|| k.clone())
            })
            .collect();
        for k in ready_keys {
            if let Some(mut v) = pending.remove(&k) {
                progress = true;
                rewrite_tool_schema_refs_map(&mut v, defs_key, &remap);
                let existing_name = hoisted_defs
                    .iter()
                    .find_map(|(hk, hv)| (hv == &v).then(|| hk.clone()));
                let canonical = if let Some(found) = existing_name {
                    found
                } else if !hoisted_defs.contains_key(&k) && !is_reserved_top_level_def(&k) {
                    hoisted_defs.insert(k.clone(), v);
                    k.clone()
                } else {
                    let bytes = serde_json::to_vec(&v).unwrap_or_default();
                    let hash = crate::store::sha256_bytes(&bytes);
                    let hashed = format!("{k}_{}", &hash[..8]);
                    if !hoisted_defs.contains_key(&hashed) {
                        hoisted_defs.insert(hashed.clone(), v);
                    }
                    hashed
                };
                remap.insert(k, canonical);
            }
        }
    }
    if !pending.is_empty() {
        for k in pending.keys() {
            remap.insert(k.clone(), format!("{prefix}__{k}"));
        }
        for (k, mut v) in pending {
            rewrite_tool_schema_refs_map(&mut v, defs_key, &remap);
            let target = remap
                .get(&k)
                .cloned()
                .unwrap_or_else(|| format!("{prefix}__{k}"));
            hoisted_defs.insert(target, v);
        }
    }
    rewrite_tool_schema_refs_map(&mut inp, defs_key, &remap);
    apply_post_rewrite_hot_tool_refs(name, defs_key, &mut inp);
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["id", "tool", "input"],
        "properties": {
            "id": {"type": "string", "minLength": 1},
            "tool": {"const": name},
            "input": inp
        }
    })
}

/// Static Unix-second bounds for GBNF/llguidance/xgrammar grammar cacheability.
const STATIC_UNIX_SECONDS_MIN: i64 = 1_700_000_000;
const STATIC_UNIX_SECONDS_MAX: i64 = 3_999_999_999;

/// Hot-path active tools receiving full typed schemas inside `ACTIVE_SCHEMA`.
/// Every other discoverable tool in `tools::NAMES` is accepted via one disjoint
/// generic fallback branch (`{"id", "tool", "input": object}`).
const ACTIVE_HOT_TYPED_TOOLS: &[&str] = &[
    "peer.respond",
    "peer.message",
    "peer.invite",
    "human.request",
    "work.outcome",
    "work.propose_agreement",
    "work.agreement_position",
    "work.handoff",
    "work.commitment",
    "work.leave",
    "result.review",
    "result.reviews",
    "asset.read",
    "asset.find",
    "asset.search",
    "asset.save",
    "asset.register",
    "asset.feedback",
    "workspace.list",
    "workspace.open",
    "workspace.find",
    "workspace.write",
    "workspace.edit",
    "command.local",
    "web.search",
    "web.browse",
    "web.fetch",
    "result.deliver",
    "persona.read",
    "development.update",
    "development.close",
    "persona.patch",
    "persona.assess",
    "tools.search",
    "tools.describe",
];

/// Compact social/fellowship typed tool subset for Evening Tea (`ACTIVE_SOCIAL_SCHEMA`),
/// cutting social room wire schemas from ~48 KB down to ~12–15 KB while still accepting
/// voluntary use of other active tools via the disjoint generic fallback branch.
const ACTIVE_SOCIAL_TYPED_TOOLS: &[&str] = &[
    "peer.message",
    "peer.invite",
    "work.leave",
    "asset.read",
    "asset.find",
    "asset.search",
    "asset.save",
    "persona.read",
    "persona.patch",
    "persona.assess",
    "development.update",
    "development.close",
    "tools.search",
    "tools.describe",
];

/// Inspection, messaging, and response tools allowed for active `!accepted`
/// invitees before committing (`Born != Invited != In the Room != Promised`).
const UNACCEPTED_ALLOWED_TOOLS: &[&str] = &[
    "peer.respond",
    "peer.message",
    "asset.read",
    "asset.find",
    "asset.list",
    "asset.search",
    "asset.history",
    "asset.deliveries",
    // Note: `asset.feedback_history`, `work.requests`, `work.outcomes`, `human.requests`,
    // and `result.reviews` are intentionally omitted here because disallowed mutation tools
    // (`asset.feedback`, `work.request`, `work.outcome`, `human.request`, `result.review`)
    // are strict prefixes of them, creating GBNF prefix traps during unaccepted turns.
    // Pre-acceptance inspection already has `tray_2_commission` registers and `asset.read`.
    "asset.zip_members",
    "asset.read_zip_text",
    "asset.compare_zips",
    "workspace.list",
    "workspace.open",
    "workspace.find",
    "tools.search",
    "tools.describe",
    "persona.read",
    "persona.revision_uses",
    "persona.paths",
    "persona.replay_input",
    "history.search",
    "experience.search",
    "experience.images",
    "development.search",
    "relationship.contacts",
    "relationship.history",
    "work.briefs",
    "work.sources",
    "work.agreements",
    "work.deliveries",
    "result.prior_checks",
    "result.after_issue",
];

/// Whether `name` is permitted before a persona has accepted its work invitation
/// (`Born != Invited != In the Room != Promised`).
pub(super) fn is_unaccepted_allowed_tool(name: &str) -> bool {
    UNACCEPTED_ALLOWED_TOOLS.contains(&name)
}

/// Lean 4-tool subset for accepted context recovery turns (`RECOVERY_ACCEPTED_SCHEMA`).
pub(super) const RECOVERY_ACCEPTED_TYPED_TOOLS: &[&str] = &[
    "asset.read",
    "asset.find",
    "workspace.list",
    "workspace.open",
];

/// Lean 3-tool subset for unaccepted context recovery turns (`RECOVERY_UNACCEPTED_SCHEMA`).
/// Includes `peer.respond` and omits workspace tools disallowed before acceptance.
pub(super) const RECOVERY_UNACCEPTED_TYPED_TOOLS: &[&str] = &[
    "peer.respond",
    "asset.read",
    "asset.find",
];

/// Minimal selector for the static `OnceLock` wire schemas used by local LLMs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalLlmSchemaContext {
    pub active: bool,
    pub accepted: bool,
    pub has_birth_candidate: bool,
    pub context_recovery: bool,
}

static BIRTH_INIT_SCHEMA: OnceLock<Value> = OnceLock::new();
static BIRTH_ADOPT_SCHEMA: OnceLock<Value> = OnceLock::new();
static ACTIVE_UNACCEPTED_SCHEMA: OnceLock<Value> = OnceLock::new();
static ACTIVE_ACCEPTED_SCHEMA: OnceLock<Value> = OnceLock::new();
static ACTIVE_SOCIAL_SCHEMA: OnceLock<Value> = OnceLock::new();
static RECOVERY_UNACCEPTED_SCHEMA: OnceLock<Value> = OnceLock::new();
static RECOVERY_ACCEPTED_SCHEMA: OnceLock<Value> = OnceLock::new();

/// Return one of the 100%-static `OnceLock`-cached DecisionV4 wire schemas for
/// `AccessMode::LocalLlm` / `AccessMode::ColabCli`, routing accepted Evening Tea
/// social rooms to the compact `ACTIVE_SOCIAL_SCHEMA`.
pub fn local_llm_decision_schema_for_mode(
    ctx: &LocalLlmSchemaContext,
    is_social: bool,
) -> Value {
    if ctx.active && !ctx.context_recovery && ctx.accepted && is_social {
        return ACTIVE_SOCIAL_SCHEMA
            .get_or_init(|| build_active_schema_with_typed_tools(true, ACTIVE_SOCIAL_TYPED_TOOLS))
            .clone();
    }
    local_llm_decision_schema(ctx)
}

/// Return one of 6 100%-static `OnceLock`-cached DecisionV4 wire schemas for
/// `AccessMode::LocalLlm`:
/// - `birth_init_schema` (`!ctx.active && !ctx.has_birth_candidate`)
/// - `birth_adopt_schema` (`!ctx.active && ctx.has_birth_candidate`)
/// - `recovery_accepted_schema` (`ctx.active && ctx.context_recovery && ctx.accepted`)
/// - `recovery_unaccepted_schema` (`ctx.active && ctx.context_recovery && !ctx.accepted`)
/// - `active_unaccepted_schema` (`ctx.active && !ctx.accepted`)
/// - `active_accepted_schema` (`ctx.active && ctx.accepted`, omits `peer.respond`)
///
/// Zero per-turn dynamic enums and zero per-turn `invocation` constants so
/// llama.cpp / vLLM / SGLang compile each grammar once with 100% cache hits.
pub fn local_llm_decision_schema(ctx: &LocalLlmSchemaContext) -> Value {
    if !ctx.active {
        if ctx.has_birth_candidate {
            BIRTH_ADOPT_SCHEMA
                .get_or_init(|| build_birth_schema(true))
                .clone()
        } else {
            BIRTH_INIT_SCHEMA
                .get_or_init(|| build_birth_schema(false))
                .clone()
        }
    } else if ctx.context_recovery {
        if ctx.accepted {
            RECOVERY_ACCEPTED_SCHEMA
                .get_or_init(|| build_recovery_schema(true))
                .clone()
        } else {
            RECOVERY_UNACCEPTED_SCHEMA
                .get_or_init(|| build_recovery_schema(false))
                .clone()
        }
    } else if ctx.accepted {
        ACTIVE_ACCEPTED_SCHEMA
            .get_or_init(|| build_active_schema(true))
            .clone()
    } else {
        ACTIVE_UNACCEPTED_SCHEMA
            .get_or_init(|| build_active_schema(false))
            .clone()
    }
}

/// Static regex for retained exact handles (`object:<64hex>` or `<valid_kind>:<id>@<rev>`).
/// 100% static so GBNF/llguidance caches once while physically preventing prose sentences
/// or invented handle kinds (like `initial_seed:solis@1`) on 4B–14B local/Colab models.
const STATIC_HANDLE_PATTERN: &str = r"^(object:[0-9a-f]{64}|(persona|work|asset|candidate|assessment|delivery|outcome|agreement|agreement_position|development|experience|package_review|human_request|human_task_role|departure|dissolution|character_use|decision_effects|question_use|relationship|command_run|asset_feedback|handoff|acceptance|responsibility_acceptance|installation|participation|project_view|adoption|job):[A-Za-z0-9_./-]+@[0-9]+)$";
const STATIC_HANDLE_OR_ALIAS_PATTERN: &str = r"^(\$[A-Za-z0-9_-]+|object:[0-9a-f]{64}|(persona|work|asset|candidate|assessment|delivery|outcome|agreement|agreement_position|development|experience|package_review|human_request|human_task_role|departure|dissolution|character_use|decision_effects|question_use|relationship|command_run|asset_feedback|handoff|acceptance|responsibility_acceptance|installation|participation|project_view|adoption|job):[A-Za-z0-9_./-]+@[0-9]+)$";
const STATIC_CANDIDATE_PATTERN: &str = r"^candidate:candidate-[0-9a-f]{12}@[0-9]+$";
const STATIC_CANDIDATE_OR_ALIAS_PATTERN: &str =
    r"^(\$[A-Za-z0-9_-]+|candidate:candidate-[0-9a-f]{12}@[0-9]+)$";
const STATIC_DELIVERY_OR_ALIAS_PATTERN: &str =
    r"^(\$[A-Za-z0-9_-]+|delivery:[A-Za-z0-9_./-]+@[0-9]+)$";
const STATIC_ASSET_OR_ALIAS_PATTERN: &str =
    r"^(\$[A-Za-z0-9_-]+|asset:[A-Za-z0-9_./-]+@[0-9]+)$";
const STATIC_PACKAGE_REVIEW_OR_ALIAS_PATTERN: &str =
    r"^(\$[A-Za-z0-9_-]+|package_review:[A-Za-z0-9_./-]+@[0-9]+)$";
const STATIC_WORK_PATTERN: &str = r"^work:[A-Za-z0-9_./-]+@[0-9]+$";
const STATIC_AGREEMENT_OR_ALIAS_PATTERN: &str =
    r"^(\$[A-Za-z0-9_-]+|agreement:[A-Za-z0-9_./-]+@[0-9]+)$";
const STATIC_AGREEMENT_POSITION_OR_ALIAS_PATTERN: &str =
    r"^(\$[A-Za-z0-9_-]+|agreement_position:[A-Za-z0-9_./-]+@[0-9]+)$";
const STATIC_OUTCOME_OR_ALIAS_PATTERN: &str =
    r"^(\$[A-Za-z0-9_-]+|outcome:[A-Za-z0-9_./-]+@[0-9]+)$";
const STATIC_HANDOFF_PATTERN: &str = r"^handoff:[A-Za-z0-9_./-]+@[0-9]+$";
const STATIC_ASSET_FEEDBACK_OR_ALIAS_PATTERN: &str =
    r"^(\$[A-Za-z0-9_-]+|asset_feedback:[A-Za-z0-9_./-]+@[0-9]+)$";
const STATIC_DEVELOPMENT_OR_ALIAS_PATTERN: &str =
    r"^(\$[A-Za-z0-9_-]+|development:[A-Za-z0-9_./-]+@[0-9]+)$";
const STATIC_EXPERIENCE_PATTERN: &str = r"^experience:[A-Za-z0-9_./-]+@[0-9]+$";
const STATIC_EXPERIENCE_EVENT_PATTERN: &str = r"^experience:event-[0-9]+@1$";
const STATIC_PARTICIPATION_PATTERN: &str = r"^participation:[A-Za-z0-9_./-]+@[0-9]+$";
const STATIC_ASSESSMENT_PATTERN: &str = r"^assessment:[A-Za-z0-9_./-]+@[0-9]+$";
const STATIC_CHARACTER_USE_PATTERN: &str = r"^character_use:[A-Za-z0-9_./-]+@[0-9]+$";
const STATIC_ACTIVE_MODEL_PATTERN: &str = r"^(object:)?[0-9a-f]{64}$";
const STATIC_PERSONA_ID_PATTERN: &str = r"^[a-z0-9][a-z0-9_-]*$";
const STATIC_MESSAGE_TO_PATTERN: &str = r"^[^*\s][^\s]*$";
const STATIC_SHA256_PATTERN: &str = r"^[0-9a-f]{64}$";

fn insert_common_pattern_defs(defs: &mut serde_json::Map<String, Value>) {
    defs.insert(
        "Handle".into(),
        json!({"type": "string", "pattern": STATIC_HANDLE_PATTERN}),
    );
    defs.insert(
        "HandleOrAlias".into(),
        json!({"type": "string", "pattern": STATIC_HANDLE_OR_ALIAS_PATTERN}),
    );
    defs.insert(
        "PersonaId".into(),
        json!({"type": "string", "minLength": 1, "pattern": STATIC_PERSONA_ID_PATTERN}),
    );
    defs.insert(
        "Candidate".into(),
        json!({"type": "string", "pattern": STATIC_CANDIDATE_PATTERN}),
    );
    defs.insert(
        "AssetOrAlias".into(),
        json!({"type": "string", "pattern": STATIC_ASSET_OR_ALIAS_PATTERN}),
    );
    defs.insert(
        "Sha256".into(),
        json!({"type": "string", "pattern": STATIC_SHA256_PATTERN}),
    );
}

fn static_handle_schema() -> Value {
    json!({"$ref": "#/$defs/Handle"})
}

fn static_handle_or_alias_schema() -> Value {
    json!({"$ref": "#/$defs/HandleOrAlias"})
}

fn static_persona_id_schema() -> Value {
    json!({"$ref": "#/$defs/PersonaId"})
}

fn static_candidate_schema() -> Value {
    json!({"$ref": "#/$defs/Candidate"})
}

fn static_sha256_schema() -> Value {
    json!({"$ref": "#/$defs/Sha256"})
}

fn static_work_judgment_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["status", "reason", "evidence", "remaining"],
        "properties": {
            "status": {
                "type": "string",
                "enum": [
                    "ongoing",
                    "blocked",
                    "partial",
                    "individual_sufficient",
                    "shared_sufficient"
                ]
            },
            "reason": {"type": "string", "minLength": 1},
            "evidence": {
                "type": "array",
                "maxItems": 16,
                "items": static_handle_schema()
            },
            "remaining": {
                "type": "array",
                "maxItems": 16,
                "items": {"type": "string"}
            }
        }
    })
}

fn static_context_resource_schema() -> Value {
    json!({
        "oneOf": [
            static_handle_or_alias_schema(),
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["reference", "considered"],
                "properties": {
                    "reference": {
                        "oneOf": [
                            {"const": "this_decision"},
                            static_handle_or_alias_schema()
                        ]
                    },
                    "considered": static_handle_schema()
                }
            },
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["reference", "start", "end"],
                "properties": {
                    "reference": static_handle_or_alias_schema(),
                    "start": {"type": "integer", "minimum": 0},
                    "end": {"type": "integer", "minimum": 0}
                }
            }
        ]
    })
}

fn static_unix_opt_schema() -> Value {
    json!({
        "anyOf": [
            {"type": "null"},
            {
                "type": "integer",
                "minimum": STATIC_UNIX_SECONDS_MIN,
                "maximum": STATIC_UNIX_SECONDS_MAX
            }
        ]
    })
}

fn static_continuation_schema(include_peer_waits: bool) -> Value {
    let mut wait_props = json!({
        "kind": {"const": "wait"},
        "reason": {"type": "string", "minLength": 1},
        "wake_at_unix": static_unix_opt_schema(),
        "on_events": {
            "type": "array",
            "maxItems": 12,
            "items": {"type": "string", "minLength": 1}
        }
    });
    if include_peer_waits {
        if let Some(obj) = wait_props.as_object_mut() {
            obj.insert(
                "on_peer_settled".into(),
                json!({
                    "type": "array",
                    "maxItems": 6,
                    "items": {"type": "string", "pattern": STATIC_PARTICIPATION_PATTERN}
                }),
            );
            obj.insert(
                "on_peer_publication".into(),
                json!({
                    "type": "array",
                    "maxItems": 6,
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["peer", "kind"],
                        "properties": {
                            "peer": {"type": "string", "minLength": 1},
                            "kind": {"type": "string", "enum": ["delivery", "package_review"]}
                        }
                    }
                }),
            );
        }
    }
    json!({
        "oneOf": [
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["kind", "purpose"],
                "properties": {
                    "kind": {"const": "ready"},
                    "purpose": {"type": "string", "minLength": 1}
                }
            },
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["kind", "reason", "wake_at_unix"],
                "properties": wait_props
            },
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["kind", "reason"],
                "properties": {
                    "kind": {"const": "stop"},
                    "reason": {"type": "string", "minLength": 1}
                }
            }
        ]
    })
}

fn static_named_edit_schema(
    in_axes: &[&str],
    out_axes: &[&str],
    require_expected: bool,
) -> Value {
    let mut schema = json!({
        "oneOf": [
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["bias", "value"],
                "properties": {
                    "bias": {"type": "string", "enum": out_axes},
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
                    "value": {"type": "number"}
                }
            },
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["hidden_unit", "input", "value"],
                "properties": {
                    "hidden_unit": {"type": "integer", "minimum": 0, "maximum": 5},
                    "input": {"type": "string", "enum": in_axes},
                    "channel": {"type": "string", "enum": ["value", "known"]},
                    "value": {"type": "number"}
                }
            },
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["hidden_bias", "value"],
                "properties": {
                    "hidden_bias": {"type": "integer", "minimum": 0, "maximum": 5},
                    "value": {"type": "number"}
                }
            },
            {
                "type": "object",
                "additionalProperties": false,
                "required": ["output", "hidden_unit", "value"],
                "properties": {
                    "output": {"type": "string", "enum": out_axes},
                    "hidden_unit": {"type": "integer", "minimum": 0, "maximum": 5},
                    "value": {"type": "number"}
                }
            }
        ]
    });
    if require_expected {
        if let Some(branches) = schema.get_mut("oneOf").and_then(Value::as_array_mut) {
            for branch in branches {
                if let Some(props) = branch.get_mut("properties").and_then(Value::as_object_mut) {
                    props.insert("expected".into(), json!({"type": "number"}));
                }
                ensure_required_field(branch, "expected");
            }
        }
    }
    schema
}

fn static_no_change_slot_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["kind"],
        "properties": {
            "kind": {"const": "no_change"},
            "reason": {"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]}
        }
    })
}

fn static_preserve_model_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["kind"],
        "properties": {
            "kind": {"const": "preserve"}
        }
    })
}

fn build_birth_schema(has_birth_candidate: bool) -> Value {
    let contract = FeatureContract::standard_ref();
    let in_axes: Vec<&str> = contract.inputs.iter().map(|a| a.id.as_str()).collect();
    let out_axes: Vec<&str> = contract.outputs.iter().map(|a| a.id.as_str()).collect();
    let contract_digest = FeatureContract::standard_digest();

    let mut defs = serde_json::Map::new();
    insert_common_pattern_defs(&mut defs);
    defs.insert("WorkJudgment".into(), static_work_judgment_schema());
    defs.insert(
        "NamedEdit".into(),
        static_named_edit_schema(&in_axes, &out_axes, false),
    );
    defs.insert(
        "InitOperation".into(),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "tool", "input"],
            "properties": {
                "id": {"type": "string", "minLength": 1},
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
                                "persona": static_persona_id_schema(),
                                "contract": {"const": contract_digest},
                                "predecessor": {"type": "null"},
                                "hidden_units": {"type": "integer", "minimum": 0, "maximum": 6},
                                "intent": {"type": "string", "minLength": 1},
                                "evidence": {
                                    "type": "array",
                                    "maxItems": 4,
                                    "items": static_handle_schema()
                                }
                            }
                        },
                        "named_parameters": {
                            "type": "array",
                            "minItems": 1,
                            "maxItems": 64,
                            "items": {"$ref": "#/$defs/NamedEdit"}
                        }
                    }
                }
            }
        }),
    );
    defs.insert(
        "BirthMaintenance".into(),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["kind", "character", "archive"],
            "properties": {
                "kind": {"const": "detailed"},
                "character": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["kind", "reason"],
                    "properties": {
                        "kind": {"const": "change"},
                        "considered_experience": {
                            "type": "array",
                            "maxItems": 4,
                            "items": static_handle_schema()
                        },
                        "reason": {"type": "string", "minLength": 1}
                    }
                },
                "archive": static_no_change_slot_schema()
            }
        }),
    );
    defs.insert(
        "BirthNextContext".into(),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["appraisal", "references", "tools", "working_note"],
            "properties": {
                "appraisal": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["kind"],
                    "properties": {
                        "kind": {"const": "keep"}
                    }
                },
                "references": {
                    "type": "array",
                    "maxItems": 0
                },
                "tools": {
                    "type": "array",
                    "maxItems": 0
                },
                "working_note": {"type": "string"},
                "reason": {"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]}
            }
        }),
    );
    defs.insert(
        "BirthContinuation".into(),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["kind", "purpose"],
            "properties": {
                "kind": {"const": "ready"},
                "purpose": {"type": "string", "minLength": 1}
            }
        }),
    );

    let init_branch = json!({
        "type": "object",
        "additionalProperties": false,
        "required": [
            "version",
            "invocation",
            "work",
            "operations",
            "maintenance",
            "next_model",
            "next_context",
            "continuation",
            "reply"
        ],
        "properties": {
            "version": {"const": 4},
            "invocation": {"type": "string", "minLength": 1},
            "work": {"$ref": "#/$defs/WorkJudgment"},
            "operations": {
                "type": "array",
                "minItems": 1,
                "maxItems": 1,
                "items": {"$ref": "#/$defs/InitOperation"}
            },
            "maintenance": {"$ref": "#/$defs/BirthMaintenance"},
            "next_model": static_preserve_model_schema(),
            "next_context": {"$ref": "#/$defs/BirthNextContext"},
            "continuation": {"$ref": "#/$defs/BirthContinuation"},
            "reply": {"type": "null"},
            "reply_to": {"type": "null"}
        }
    });

    let adoption_branch = json!({
        "type": "object",
        "additionalProperties": false,
        "required": [
            "version",
            "invocation",
            "work",
            "operations",
            "maintenance",
            "next_model",
            "next_context",
            "continuation",
            "reply"
        ],
        "properties": {
            "version": {"const": 4},
            "invocation": {"type": "string", "minLength": 1},
            "work": {"$ref": "#/$defs/WorkJudgment"},
            "operations": {"type": "array", "maxItems": 0},
            "maintenance": {"$ref": "#/$defs/BirthMaintenance"},
            "next_model": {
                "type": "object",
                "additionalProperties": false,
                "required": ["kind", "candidate", "expected_model", "reason"],
                "properties": {
                    "kind": {"const": "activate"},
                    "candidate": static_candidate_schema(),
                    "current_development": {"type": "null"},
                    "follow_up": {"type": "null"},
                    "expected_model": {"type": "null"},
                    "reason": {"type": "string", "minLength": 1}
                }
            },
            "next_context": {"$ref": "#/$defs/BirthNextContext"},
            "continuation": {"$ref": "#/$defs/BirthContinuation"},
            "reply": {"type": "null"},
            "reply_to": {"type": "null"}
        }
    });

    let mut schema = if has_birth_candidate {
        json!({
            "oneOf": [adoption_branch, init_branch],
            "$defs": Value::Object(defs)
        })
    } else {
        let mut root = init_branch;
        if let Some(obj) = root.as_object_mut() {
            obj.insert("$defs".into(), Value::Object(defs));
        }
        root
    };
    prune_unreachable_defs(&mut schema, "$defs");
    schema
}

fn build_active_schema(accepted: bool) -> Value {
    build_active_schema_with_typed_tools(accepted, ACTIVE_HOT_TYPED_TOOLS)
}

fn build_active_schema_with_typed_tools(accepted: bool, typed_pool: &[&str]) -> Value {
    let mut defs = serde_json::Map::new();
    insert_common_pattern_defs(&mut defs);

    // Hot typed branches + 1 disjoint generic fallback branch.
    // When `accepted == true`, omit `peer.respond` completely so active participants
    // never re-answer their invitation. When `accepted == false`, restrict operations
    // to the unaccepted-allowed inspection/messaging/respond subset (with `peer.respond`
    // offered cleanly as a typed branch and `minItems: 0` so invitees can inspect scope,
    // ask a side question, or run an operation-free `appraisal: refresh` before deciding).
    let mut op_branches = Vec::with_capacity(typed_pool.len() + 1);
    let mut typed_tools: Vec<&str> = Vec::with_capacity(typed_pool.len());
    for &tool in typed_pool {
        let include = if accepted {
            tool != "peer.respond"
        } else {
            UNACCEPTED_ALLOWED_TOOLS.contains(&tool)
        };
        if include {
            typed_tools.push(tool);
            op_branches.push(build_one_tool_branch(tool, "$defs", &mut defs));
        }
    }
    let other_tools: Vec<&str> = if accepted {
        super::tools::NAMES
            .iter()
            .map(|(n, _)| *n)
            .filter(|n| {
                *n != "persona.initialize"
                    && *n != "peer.respond"
                    && !typed_tools.contains(n)
            })
            .collect()
    } else {
        UNACCEPTED_ALLOWED_TOOLS
            .iter()
            .copied()
            .filter(|n| !typed_tools.contains(n))
            .collect()
    };
    if !other_tools.is_empty() {
        op_branches.push(json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "tool", "input"],
            "properties": {
                "id": {"type": "string", "minLength": 1},
                "tool": {"type": "string", "enum": other_tools},
                "input": {"type": "object"}
            }
        }));
    }

    let selectable_tools: Vec<&str> = if accepted {
        super::tools::NAMES
            .iter()
            .map(|(n, _)| *n)
            .filter(|n| *n != "persona.initialize" && *n != "peer.respond")
            .collect()
    } else {
        UNACCEPTED_ALLOWED_TOOLS.to_vec()
    };

    defs.insert("WorkJudgment".into(), static_work_judgment_schema());
    defs.insert("Operation".into(), json!({"oneOf": op_branches}));
    defs.insert("ContextResource".into(), static_context_resource_schema());

    defs.insert(
        "Revisit".into(),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["condition"],
            "properties": {
                "condition": {"type": "string", "minLength": 1},
                "at_unix": static_unix_opt_schema(),
                "event_kind": {"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]},
                "on_events": {
                    "type": "array",
                    "maxItems": 12,
                    "items": {"type": "string", "minLength": 1}
                },
                "work": {"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]}
            }
        }),
    );

    defs.insert(
        "PersonalMaintenance".into(),
        json!({
            "oneOf": [
                static_no_change_slot_schema(),
                {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["kind", "question", "revisit"],
                    "properties": {
                        "kind": {"const": "defer"},
                        "question": {"type": "string", "minLength": 1},
                        "base": {"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]},
                        "revisit": {"$ref": "#/$defs/Revisit"},
                        "considered_experience": {
                            "type": "array",
                            "maxItems": 8,
                            "items": static_handle_schema()
                        },
                        "reason": {"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]}
                    }
                },
                {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["kind", "reason"],
                    "properties": {
                        "kind": {"const": "change"},
                        "considered_experience": {
                            "type": "array",
                            "maxItems": 8,
                            "items": static_handle_schema()
                        },
                        "reason": {"type": "string", "minLength": 1}
                    }
                }
            ]
        }),
    );

    let mut archive_branches = vec![
        static_no_change_slot_schema(),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["kind", "reason"],
            "properties": {
                "kind": {"const": "defer"},
                "reason": {"type": "string", "minLength": 1}
            }
        }),
    ];
    if accepted {
        archive_branches.push(json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["kind", "reason"],
            "properties": {
                "kind": {"const": "change"},
                "reason": {"type": "string", "minLength": 1}
            }
        }));
    }
    defs.insert(
        "ArchiveMaintenance".into(),
        json!({"oneOf": archive_branches}),
    );

    defs.insert(
        "MaintenanceSlot".into(),
        json!({
            "oneOf": [
                static_no_change_slot_schema(),
                {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["kind", "character", "archive"],
                    "properties": {
                        "kind": {"const": "detailed"},
                        "character": {"$ref": "#/$defs/PersonalMaintenance"},
                        "archive": {"$ref": "#/$defs/ArchiveMaintenance"}
                    }
                }
            ]
        }),
    );

    defs.insert(
        "NextModel".into(),
        json!({
            "oneOf": [
                static_preserve_model_schema(),
                {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["kind", "candidate", "expected_model", "reason"],
                    "properties": {
                        "kind": {"const": "activate"},
                        "candidate": static_candidate_schema(),
                        "current_development": {"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]},
                        "follow_up": {"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]},
                        "expected_model": static_sha256_schema(),
                        "reason": {"type": "string", "minLength": 1}
                    }
                },
                {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["kind", "model", "expected_model", "reason", "evidence"],
                    "properties": {
                        "kind": {"const": "rollback"},
                        "model": {"type": "string", "minLength": 1},
                        "expected_model": {"type": "string", "minLength": 1},
                        "reason": {"type": "string", "minLength": 1},
                        "evidence": {
                            "type": "array",
                            "minItems": 1,
                            "maxItems": 6,
                            "items": static_handle_schema()
                        }
                    }
                }
            ]
        }),
    );

    let contract = FeatureContract::standard_ref();
    let in_axes: Vec<&str> = contract.inputs.iter().map(|a| a.id.as_str()).collect();
    let out_axes: Vec<&str> = contract.outputs.iter().map(|a| a.id.as_str()).collect();

    defs.insert(
        "PatchNamedEdit".into(),
        static_named_edit_schema(&in_axes, &out_axes, true),
    );

    defs.insert(
        "AppraisalReconsideration".into(),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["condition"],
            "properties": {
                "condition": {"type": "string", "minLength": 1},
                "at_unix": static_unix_opt_schema(),
                "event_kind": {"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]}
            }
        }),
    );

    defs.insert(
        "Appraisal".into(),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["features"],
            "properties": {
                "features": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 18,
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["axis", "value", "evidence", "interpretation"],
                        "properties": {
                            "axis": {"type": "string", "enum": &in_axes},
                            "value": {"type": "number", "minimum": -1.0, "maximum": 1.0},
                            "evidence": {
                                "type": "array",
                                "minItems": 1,
                                "maxItems": 8,
                                "items": static_handle_schema()
                            },
                            "interpretation": {"type": "string", "minLength": 1}
                        }
                    }
                },
                "reconsideration": {
                    "anyOf": [
                        {"type": "null"},
                        {"$ref": "#/$defs/AppraisalReconsideration"}
                    ]
                }
            }
        }),
    );

    defs.insert(
        "AssessProbe".into(),
        json!({
            "oneOf": [
                {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["situation", "appraisal"],
                    "properties": {
                        "situation": {"type": "string", "minLength": 1},
                        "appraisal": {"$ref": "#/$defs/Appraisal"},
                        "references": {
                            "type": "array",
                            "maxItems": 8,
                            "items": static_handle_or_alias_schema()
                        },
                        "include_no_character": {"type": "boolean"},
                        "probe_role": {
                            "anyOf": [
                                {"type": "null"},
                                {"type": "string", "enum": ["target_case", "counterexample_non_goal"]}
                            ]
                        }
                    }
                },
                {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["replay_decision"],
                    "properties": {
                        "replay_decision": {"type": "string", "pattern": STATIC_EXPERIENCE_PATTERN},
                        "reappraisal": {
                            "anyOf": [
                                {"type": "null"},
                                {"$ref": "#/$defs/Appraisal"}
                            ]
                        },
                        "references": {
                            "type": "array",
                            "maxItems": 8,
                            "items": static_handle_or_alias_schema()
                        },
                        "include_no_character": {"type": "boolean"},
                        "probe_role": {
                            "anyOf": [
                                {"type": "null"},
                                {"type": "string", "enum": ["target_case", "counterexample_non_goal"]}
                            ]
                        }
                    }
                }
            ]
        }),
    );

    defs.insert(
        "AppraisalChoice".into(),
        json!({
            "oneOf": [
                {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["kind"],
                    "properties": {
                        "kind": {"const": "keep"}
                    }
                },
                {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["kind", "reason"],
                    "properties": {
                        "kind": {"const": "baseline"},
                        "reason": {"type": "string", "minLength": 1}
                    }
                },
                {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["kind", "appraisal", "reason"],
                    "properties": {
                        "kind": {"const": "evaluate"},
                        "appraisal": {"$ref": "#/$defs/Appraisal"},
                        "reason": {"type": "string", "minLength": 1}
                    }
                },
                {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["kind", "appraisal", "reason"],
                    "properties": {
                        "kind": {"const": "refresh"},
                        "appraisal": {"$ref": "#/$defs/Appraisal"},
                        "reason": {"type": "string", "minLength": 1}
                    }
                }
            ]
        }),
    );

    defs.insert(
        "NextContext".into(),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["appraisal", "references", "tools", "working_note"],
            "properties": {
                "appraisal": {"$ref": "#/$defs/AppraisalChoice"},
                "references": {
                    "type": "array",
                    "maxItems": 16,
                    "items": {"$ref": "#/$defs/ContextResource"}
                },
                "tools": {
                    "type": "array",
                    "maxItems": 16,
                    "items": {"type": "string", "enum": selectable_tools}
                },
                "working_note": {"type": "string"},
                "reason": {"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]}
            }
        }),
    );

    defs.insert("Continuation".into(), static_continuation_schema(true));

    let operations_schema = json!({
        "type": "array",
        "minItems": 0,
        "maxItems": 12,
        "items": {"$ref": "#/$defs/Operation"}
    });

    let mut schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": [
            "version",
            "invocation",
            "work",
            "operations",
            "maintenance",
            "next_model",
            "next_context",
            "continuation",
            "reply"
        ],
        "properties": {
            "version": {"const": 4},
            "invocation": {"type": "string", "minLength": 1},
            "work": {"$ref": "#/$defs/WorkJudgment"},
            "operations": operations_schema,
            "maintenance": {"$ref": "#/$defs/MaintenanceSlot"},
            "next_model": {"$ref": "#/$defs/NextModel"},
            "next_context": {"$ref": "#/$defs/NextContext"},
            "continuation": {"$ref": "#/$defs/Continuation"},
            "reply": {"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]},
            "reply_to": {"anyOf": [{"type": "null"}, {"type": "string", "pattern": "^experience:event-[0-9]+@1$"}]}
        },
        "$defs": Value::Object(defs)
    });
    prune_unreachable_defs(&mut schema, "$defs");
    schema
}

fn build_recovery_schema(accepted: bool) -> Value {
    let mut defs = serde_json::Map::new();
    insert_common_pattern_defs(&mut defs);
    let typed_tools = if accepted {
        RECOVERY_ACCEPTED_TYPED_TOOLS
    } else {
        RECOVERY_UNACCEPTED_TYPED_TOOLS
    };
    let mut op_branches = Vec::with_capacity(typed_tools.len());
    for &tool in typed_tools {
        op_branches.push(build_one_tool_branch(tool, "$defs", &mut defs));
    }

    let selectable_tools: Vec<&str> = if accepted {
        super::tools::NAMES
            .iter()
            .map(|(n, _)| *n)
            .filter(|n| *n != "persona.initialize" && *n != "peer.respond")
            .collect()
    } else {
        UNACCEPTED_ALLOWED_TOOLS.to_vec()
    };

    defs.insert("WorkJudgment".into(), static_work_judgment_schema());
    defs.insert("Operation".into(), json!({"oneOf": op_branches}));
    defs.insert("ContextResource".into(), static_context_resource_schema());
    defs.insert("Continuation".into(), static_continuation_schema(false));

    let mut schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": [
            "version",
            "invocation",
            "work",
            "operations",
            "maintenance",
            "next_model",
            "next_context",
            "continuation",
            "reply"
        ],
        "properties": {
            "version": {"const": 4},
            "invocation": {"type": "string", "minLength": 1},
            "work": {"$ref": "#/$defs/WorkJudgment"},
            "operations": {
                "type": "array",
                "minItems": 0,
                "maxItems": 4,
                "items": {"$ref": "#/$defs/Operation"}
            },
            "maintenance": static_no_change_slot_schema(),
            "next_model": static_preserve_model_schema(),
            "next_context": {
                "type": "object",
                "additionalProperties": false,
                "required": ["appraisal", "references", "tools", "working_note"],
                "properties": {
                    "appraisal": {
                        "oneOf": [
                            {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["kind"],
                                "properties": {
                                    "kind": {"const": "keep"}
                                }
                            },
                            {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["kind", "reason"],
                                "properties": {
                                    "kind": {"const": "baseline"},
                                    "reason": {"type": "string", "minLength": 1}
                                }
                            }
                        ]
                    },
                    "references": {
                        "type": "array",
                        "maxItems": 16,
                        "items": {"$ref": "#/$defs/ContextResource"}
                    },
                    "tools": {
                        "type": "array",
                        "maxItems": 16,
                        "items": {"type": "string", "enum": selectable_tools}
                    },
                    "working_note": {"type": "string"},
                    "reason": {"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]}
                }
            },
            "continuation": {"$ref": "#/$defs/Continuation"},
            "reply": {"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]},
            "reply_to": {"anyOf": [{"type": "null"}, {"type": "string", "pattern": "^experience:event-[0-9]+@1$"}]}
        },
        "$defs": Value::Object(defs)
    });
    prune_unreachable_defs(&mut schema, "$defs");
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

/// Combined character + archive maintenance slot (`no_change` fast-path or `detailed`).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MaintenanceSlot {
    NoChange {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Detailed {
        character: PersonalMaintenance,
        archive: ArchiveMaintenance,
    },
}

impl MaintenanceSlot {
    pub fn is_no_change(&self) -> bool {
        match self {
            Self::NoChange { .. } => true,
            Self::Detailed { character, archive } => {
                matches!(character, PersonalMaintenance::NoChange { .. })
                    && matches!(archive, ArchiveMaintenance::NoChange { .. })
            }
        }
    }

    pub fn character(&self) -> PersonalMaintenance {
        match self {
            Self::NoChange { reason } => PersonalMaintenance::NoChange {
                reason: reason.clone(),
            },
            Self::Detailed { character, .. } => character.clone(),
        }
    }

    pub fn archive(&self) -> ArchiveMaintenance {
        match self {
            Self::NoChange { reason } => ArchiveMaintenance::NoChange {
                reason: reason.clone(),
            },
            Self::Detailed { archive, .. } => archive.clone(),
        }
    }

    pub fn considered_experience(&self) -> &[String] {
        match self {
            Self::Detailed {
                character:
                    PersonalMaintenance::Defer {
                        considered_experience,
                        ..
                    }
                    | PersonalMaintenance::Change {
                        considered_experience,
                        ..
                    },
                ..
            } => considered_experience.as_slice(),
            _ => &[],
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ArchiveMaintenance {
    NoChange {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Defer { reason: String },
    Change { reason: String },
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum PersonalMaintenance {
    NoChange {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Defer {
        question: String,
        #[serde(default)]
        base: Option<String>,
        revisit: super::development::Revisit,
        #[serde(default)]
        considered_experience: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Change {
        #[serde(default)]
        considered_experience: Vec<String>,
        reason: String,
    },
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
        /// Null on initial activation, or exact current active model digest when replacing.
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
pub struct NextContext {
    /// Active-character appraisal posture: keep, baseline, evaluate, or refresh.
    #[serde(default)]
    pub appraisal: AppraisalChoice,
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

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AppraisalChoice {
    /// Keep existing valid contextual weather if any, or stay on baseline.
    #[default]
    Keep,
    /// Reset to baseline (all-unknown) situational inputs for the next decision.
    Baseline { reason: String },
    /// Score situational weather for subsequent decisions while acting now.
    Evaluate {
        appraisal: crate::persona_model::Appraisal,
        reason: String,
    },
    /// Two-turn breaking-news weather refresh: operation-free, reply-free ready turn
    /// returning deterministic compass needles before acting.
    Refresh {
        appraisal: crate::persona_model::Appraisal,
        reason: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AppraisalUse {
    pub evaluation: String,
    pub model: String,
    pub work_version: String,
    pub decision: String,
    pub reason: String,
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
            Self::Full(reference)
            | Self::Considered { reference, .. }
            | Self::Excerpt { reference, .. } => reference,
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
            Self::Delivery => {
                json!({"reference":reference,"title":record["title"],"scope":record["scope"]})
            }
            Self::PackageReview => {
                json!({"reference":reference,"criterion":record["criterion"],"verdict":record["verdict"]})
            }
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
    Ready { purpose: String },
    /// Pause until a chosen event, peer trigger, or optional future Unix-second timer.
    Wait {
        reason: String,
        /// Set to null when waiting for user/peer events (NEVER copy now_unix or a past timestamp; only set a future Unix timestamp strictly > now_unix if you intentionally want a timed reminder).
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
    Stop { reason: String },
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
                    let coord = describe_parameter_coordinate(
                        contract,
                        resolved.tensor,
                        resolved.row,
                        resolved.column,
                    );
                    return Err(format!(
                        "duplicate {coord} in persona.initialize — each coordinate may appear at most once"
                    ));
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

fn describe_parameter_coordinate(
    contract: &crate::persona_model::FeatureContract,
    tensor: crate::persona_model::Tensor,
    row: usize,
    column: usize,
) -> String {
    use crate::persona_model::Tensor;
    let out_name = |idx: usize| -> String {
        contract
            .outputs
            .get(idx)
            .map(|a| format!("\"{}\"", a.id))
            .unwrap_or_else(|| format!("#{idx}"))
    };
    let in_name = |col: usize| -> String {
        let axis = contract
            .inputs
            .get(col / 2)
            .map(|a| format!("\"{}\"", a.id))
            .unwrap_or_else(|| format!("#{}", col / 2));
        if col % 2 == 1 {
            format!("{axis} (known)")
        } else {
            axis
        }
    };
    match tensor {
        Tensor::Bias => format!("bias {}", out_name(row)),
        Tensor::Direct => format!("direct {} <- {}", out_name(row), in_name(column)),
        Tensor::Hidden => format!("hidden_unit {row} <- {}", in_name(column)),
        Tensor::HiddenBias => format!("hidden_bias {row}"),
        Tensor::Output => format!("output {} <- hidden_unit {column}", out_name(row)),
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
    /// Protected non-goals / counterexample commitments that this parameter revision must not degrade (Ch. IV).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub non_goals: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PersonaOrigin {
    #[default]
    FreshSeed,
    ImportedProse { source: String },
    ImportedCompass {
        package_digest: String,
        source: String,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Persona {
    pub id: String,
    pub label: String,
    pub seed: String,
    pub seed_author: String,
    #[serde(default)]
    pub origin: PersonaOrigin,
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
            Self::Social => {
                "An open social fellowship room (commitment is optional; no formal task obligation required). Choose whether to join, what to discuss, and when to leave"
            }
        }
    }
}
