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
pub struct DecisionV5 {
    /// Must be 5 (ModelPackage uses version 1).
    #[schemars(range(min = 5, max = 5))]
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

/// Canonical prompt/cloud DecisionV5 schema.
pub(super) fn decision_schema(active: bool) -> super::Result<Value> {
    let mut schema = serde_json::to_value(schemars::schema_for!(DecisionV5))?;
    if let Some(obj) = schema.as_object_mut() {
        obj.remove("$schema");
        obj.remove("title");
    }
    if let Some(ctx_res) = schema
        .get_mut("$defs")
        .and_then(|d| d.get_mut("ContextResource"))
    {
        for key in ["anyOf", "oneOf"] {
            if let Some(branches) = ctx_res.get_mut(key).and_then(Value::as_array_mut) {
                for branch in branches {
                    if branch
                        .get("properties")
                        .and_then(|p| p.get("considered"))
                        .is_some()
                    {
                        set_string_pattern(
                            branch,
                            "reference",
                            STATIC_CONSIDERED_DECISION_PATTERN,
                        );
                        set_string_pattern(
                            branch,
                            "considered",
                            STATIC_EXPERIENCE_EVENT_PATTERN,
                        );
                    }
                }
            }
        }
    }
    if active {
        let contract = FeatureContract::standard_ref();
        let in_axes: Vec<&str> = contract.inputs.iter().map(|a| a.id.as_str()).collect();
        if let Some(appraisal_props) = schema
            .get_mut("$defs")
            .and_then(|d| d.get_mut("Appraisal"))
            .and_then(|a| a.get_mut("properties"))
            .and_then(Value::as_object_mut)
        {
            appraisal_props.insert(
                "features".into(),
                json!({
                    "description": "Observed situational input features (omitted axes remain unknown).",
                    "type": "array",
                    "maxItems": in_axes.len(),
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["axis", "value", "evidence", "interpretation"],
                        "properties": {
                            "axis": {"type": "string", "enum": in_axes},
                            "value": {
                                "anyOf": [
                                    {"type": "null"},
                                    {"type": "number", "minimum": -1.0, "maximum": 1.0}
                                ]
                            },
                            "evidence": {
                                "type": "array",
                                "items": {"type": "string"}
                            },
                            "interpretation": {"type": "string", "minLength": 1}
                        }
                    }
                }),
            );
        }
        prune_unreachable_defs(&mut schema);
    } else {
        if let Some(props) = schema
            .get_mut("$defs")
            .and_then(|d| d.get_mut("NextContext"))
            .and_then(|c| c.get_mut("properties"))
            .and_then(Value::as_object_mut)
        {
            props.insert("appraisal".into(), static_keep_appraisal_schema());
        }
        prune_unreachable_defs(&mut schema);
    }
    Ok(schema)
}

fn strip_gbnf_annotations(value: &mut Value) {
    match value {
        Value::Object(map) => {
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
                if matches!(k.as_str(), "properties" | "$defs") {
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

fn collect_def_refs(value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::Object(map) => {
            if let Some(target) = map.get("$ref").and_then(Value::as_str) {
                if let Some(name) = target.strip_prefix("#/$defs/") {
                    out.insert(name.to_owned());
                }
            }
            for (k, v) in map {
                if k != "$defs" {
                    collect_def_refs(v, out);
                }
            }
        }
        Value::Array(items) => {
            for v in items {
                collect_def_refs(v, out);
            }
        }
        _ => {}
    }
}

fn rewrite_tool_schema_refs_map(value: &mut Value, remap: &BTreeMap<String, String>) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(r)) = map.get_mut("$ref") {
                if let Some(mapped) = r.strip_prefix("#/$defs/").and_then(|name| remap.get(name)) {
                    *r = format!("#/$defs/{mapped}");
                }
            }
            for child in map.values_mut() {
                rewrite_tool_schema_refs_map(child, remap);
            }
        }
        Value::Array(items) => {
            for item in items {
                rewrite_tool_schema_refs_map(item, remap);
            }
        }
        _ => {}
    }
}

fn is_reserved_top_level_def(name: &str) -> bool {
    matches!(
        name,
        "OpId"
            | "Handle"
            | "HandleOrAlias"
            | "PersonaId"
            | "Candidate"
            | "AssetOrAlias"
            | "Sha256"
            | "ObjectOrSha256"
            | "OptUnix"
            | "Experience"
            | "ExperienceEvent"
            | "Participation"
            | "Development"
            | "WorkJudgment"
            | "Operation"
            | "PeerRespondOperation"
            | "ContextResource"
            | "Revisit"
            | "PersonalMaintenance"
            | "MaintenanceSlot"
            | "NextModel"
            | "AppraisalReconsideration"
            | "Appraisal"
            | "AppraisalChoice"
            | "NextContext"
            | "WaitContinuation"
            | "Continuation"
    )
}

fn prune_unreachable_defs(schema: &mut Value) {
    let mut reachable = BTreeSet::new();
    collect_def_refs(schema, &mut reachable);
    let mut queue: Vec<String> = reachable.iter().cloned().collect();
    while let Some(name) = queue.pop() {
        if let Some(def_val) = schema.get("$defs").and_then(|d| d.get(&name)) {
            let mut found = BTreeSet::new();
            collect_def_refs(def_val, &mut found);
            for next in found {
                if reachable.insert(next.clone()) {
                    queue.push(next);
                }
            }
        }
    }
    if let Some(defs) = schema.get_mut("$defs").and_then(Value::as_object_mut) {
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
    if let Some(res_def) = inp.get_mut("$defs").and_then(|d| d.get_mut("Resource")) {
        set_array_items_ref(res_def, "sources", ref_path);
    }
}

fn set_pegboard_constraints(inp: &mut Value) {
    if let Some(peg_def) = inp.get_mut("$defs").and_then(|d| d.get_mut("PegboardMeta")) {
        set_string_min_length(peg_def, "purpose", 1);
        set_nullable_ref(peg_def, "adapted_from", "#/$defs/AssetOrAlias");
    }
}

fn set_review_subject_schema(inp: &mut Value) {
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
                            "items": {"$ref": "#/$defs/AssetOrAlias"}
                        },
                        "inputs": {
                            "type": "array",
                            "items": {"$ref": "#/$defs/HandleOrAlias"}
                        }
                    }
                }
            ]
        });
    }
}

fn apply_hot_tool_regex_constraints(name: &str, inp: &mut Value) {
    match name {
        "result.deliver" => {
            set_string_min_length(inp, "title", 1);
            set_string_min_length(inp, "supported_use", 1);
            set_array_items_ref(inp, "artifacts", "#/$defs/AssetOrAlias");
            set_array_min_items(inp, "artifacts", 1);
            set_array_items_ref(inp, "review_inputs", "#/$defs/HandleOrAlias");
            set_array_items_pattern(inp, "reviews", STATIC_PACKAGE_REVIEW_OR_ALIAS_PATTERN);
            set_array_items_ref(inp, "evidence", "#/$defs/HandleOrAlias");
            set_array_items_pattern(inp, "outcomes", STATIC_OUTCOME_OR_ALIAS_PATTERN);
            if let Some(dispatch_def) = inp.get_mut("$defs").and_then(|d| d.get_mut("Dispatch")) {
                set_string_min_length(dispatch_def, "recipient", 1);
                set_string_min_length(dispatch_def, "instructions", 1);
                set_array_items_ref(dispatch_def, "artifacts", "#/$defs/AssetOrAlias");
                set_array_min_items(dispatch_def, "artifacts", 1);
            }
        }
        "result.review" => {
            set_review_subject_schema(inp);
            set_nullable_string_pattern(inp, "expected_mandate", STATIC_WORK_PATTERN);
            set_array_items_ref(inp, "evidence", "#/$defs/HandleOrAlias");
            set_string_min_length(inp, "criterion", 1);
            set_string_min_length(inp, "finding", 1);
        }
        "result.reviews" => {
            set_review_subject_schema(inp);
            set_nullable_string_pattern(inp, "review", STATIC_PACKAGE_REVIEW_OR_ALIAS_PATTERN);
        }
        "peer.invite" => {
            set_string_ref(inp, "persona", "#/$defs/PersonaId");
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
            set_array_items_pattern(inp, "cc", STATIC_MESSAGE_TO_PATTERN);
            set_string_min_length(inp, "text", 1);
            set_array_items_ref(inp, "references", "#/$defs/HandleOrAlias");
            set_nullable_ref(inp, "reply_to", "#/$defs/ExperienceEvent");
        }
        "work.leave" => {
            set_string_min_length(inp, "reason", 1);
            set_array_items_min_length(inp, "additional_remaining", 1);
        }
        "work.outcome" => {
            set_nullable_string_pattern(inp, "id", STATIC_OUTCOME_ID_PATTERN);
            if let Some(prop) = inp
                .get_mut("properties")
                .and_then(|p| p.get_mut("expected_revision"))
            {
                *prop = json!({
                    "anyOf": [
                        {"type": "null"},
                        {"type": "integer", "minimum": 1}
                    ]
                });
            }
            set_string_min_length(inp, "description", 1);
            set_array_items_ref(inp, "artifacts", "#/$defs/AssetOrAlias");
            set_array_items_ref(inp, "evidence", "#/$defs/HandleOrAlias");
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
            set_nullable_string_pattern(
                inp,
                "previous",
                STATIC_AGREEMENT_POSITION_OR_ALIAS_PATTERN,
            );
            set_string_min_length(inp, "reason", 1);
        }
        "development.update" => {
            set_nullable_string_pattern(inp, "base", STATIC_DEVELOPMENT_OR_ALIAS_PATTERN);
            set_string_min_length(inp, "question", 1);
            set_string_min_length(inp, "interpretation", 1);
            set_string_min_length(inp, "prediction", 1);
            set_string_min_length(inp, "alternatives", 1);
            set_array_items_ref(inp, "evidence", "#/$defs/HandleOrAlias");
            set_array_min_items(inp, "evidence", 1);
            set_array_items_ref(inp, "contrary_evidence", "#/$defs/HandleOrAlias");
            set_array_items_min_length(inp, "protected_non_goals", 1);
        }
        "asset.read" | "persona.read" => {
            set_string_ref(inp, "reference", "#/$defs/HandleOrAlias");
        }
        "asset.find" => {
            set_string_ref(inp, "reference", "#/$defs/HandleOrAlias");
            set_string_min_length(inp, "query", 1);
        }
        "asset.feedback" => {
            if let Some(prop) = inp.get_mut("properties").and_then(|p| p.get_mut("kind")) {
                *prop = json!({"type": "string", "enum": ["warning", "note", "resolved"]});
            }
            set_string_ref(inp, "reference", "#/$defs/AssetOrAlias");
            set_array_items_ref(inp, "evidence", "#/$defs/HandleOrAlias");
            set_nullable_string_pattern(inp, "reply_to", STATIC_ASSET_FEEDBACK_OR_ALIAS_PATTERN);
            set_string_min_length(inp, "text", 1);
        }
        "asset.save" | "asset.register" => {
            set_string_min_length(inp, "path", 1);
            if name == "asset.register" {
                set_string_pattern(inp, "reference", STATIC_OBJECT_PATTERN);
            }
            set_nullable_ref(inp, "base", "#/$defs/AssetOrAlias");
            set_resource_sources_ref(inp, "#/$defs/HandleOrAlias");
            set_pegboard_constraints(inp);
        }
        "workspace.list" => {
            set_string_min_length(inp, "directory", 1);
        }
        "workspace.write" => {
            set_string_min_length(inp, "path", 1);
            set_nullable_ref(inp, "expected_sha256", "#/$defs/ObjectOrSha256");
        }
        "workspace.edit" => {
            set_string_min_length(inp, "path", 1);
            set_string_min_length(inp, "old_text", 1);
            set_nullable_ref(inp, "expected_sha256", "#/$defs/ObjectOrSha256");
        }
        "workspace.find" | "web.search" => {
            set_string_min_length(inp, "query", 1);
        }
        "web.browse" | "web.fetch" => {
            set_string_pattern(inp, "url", STATIC_HTTP_URL_PATTERN);
        }
        "workcell.dispatch" => {
            if let Some(props) = inp.get_mut("properties") {
                if let Some(p) = props.get_mut("surface") {
                    // Built-in workcell surfaces (gemini_web_tasks, gemini_web_chat,
                    // gemini_web_notebook, gemini_web_agent, antigravity, gemini_cli,
                    // codex, claude, claude_subscription, opencode, browser_envelope)
                    // plus any configured custom ACP agent slug; workcell.rs validates
                    // the exact slug at runtime.
                    *p = json!({
                        "type": "string",
                        "minLength": 1,
                        "pattern": "^[a-z0-9][a-z0-9_-]*$"
                    });
                }
                if let Some(p) = props.get_mut("mode") {
                    *p = json!({
                        "anyOf": [
                            {"type": "null"},
                            {"type": "string", "enum": ["task", "planning", "chat", "notebook", "agent"]}
                        ]
                    });
                }
                if let Some(p) = props.get_mut("model") {
                    *p = json!({
                        "anyOf": [
                            {"type": "null"},
                            {"type": "string", "pattern": "^[A-Za-z0-9._:/-]{1,96}$"}
                        ]
                    });
                }
            }
            set_nullable_string_pattern(inp, "parent_task_id", "^wc_[0-9a-f]{8,32}$");
            set_string_min_length(inp, "brief", 1);
        }
        "workcell.answer_consultation" => {
            set_string_pattern(inp, "consultation_id", "^cons_[0-9a-f]{8,32}$");
            set_string_min_length(inp, "reply", 1);
        }
        "workcell.cancel" => {
            set_string_pattern(inp, "task_id", "^wc_[0-9a-f]{8,32}$");
            set_string_min_length(inp, "reason", 1);
        }
        "workcell.status" => {
            set_nullable_string_pattern(inp, "task_id", "^wc_[0-9a-f]{8,32}$");
        }
        _ => {}
    }
}

fn build_one_tool_branch(
    name: &str,
    hoisted_defs: &mut serde_json::Map<String, Value>,
) -> Value {
    let mut inp = super::tools::describe_cached_ref(name)
        .ok()
        .and_then(|desc| desc.get("inputs").cloned())
        .unwrap_or_else(|| json!({"type": "object"}));
    strip_gbnf_annotations(&mut inp);
    apply_hot_tool_regex_constraints(name, &mut inp);
    let prefix = format!(
        "tool_{}",
        name.chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect::<String>()
    );
    let mut local_defs: BTreeMap<String, Value> = BTreeMap::new();
    if let Some(Value::Object(sub_defs)) = inp.as_object_mut().and_then(|obj| obj.remove("$defs")) {
        for (k, v) in sub_defs {
            local_defs.insert(k, v);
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
                collect_def_refs(v, &mut deps);
                let all_resolved = deps
                    .iter()
                    .all(|dep| dep == k || !pending.contains_key(dep));
                all_resolved.then(|| k.clone())
            })
            .collect();
        for k in ready_keys {
            if let Some(mut v) = pending.remove(&k) {
                progress = true;
                rewrite_tool_schema_refs_map(&mut v, &remap);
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
            rewrite_tool_schema_refs_map(&mut v, &remap);
            let target = remap
                .get(&k)
                .cloned()
                .unwrap_or_else(|| format!("{prefix}__{k}"));
            hoisted_defs.insert(target, v);
        }
    }
    rewrite_tool_schema_refs_map(&mut inp, &remap);
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["id", "tool", "input"],
        "properties": {
            "id": static_op_id_schema(),
            "tool": {"const": name},
            "input": inp
        }
    })
}

/// Hot-path active tools receiving full typed schemas inside `ACTIVE_ACCEPTED_SCHEMA`.
/// Every other discoverable tool in `tools::NAMES` is accepted via one disjoint
/// generic fallback branch (`{"id", "tool", "input": object}`).
const ACTIVE_HOT_TYPED_TOOLS: &[&str] = &[
    "peer.message",
    "peer.invite",
    "work.outcome",
    "work.leave",
    "work.propose_agreement",
    "work.agreement_position",
    "work.deliveries",
    "result.review",
    "result.reviews",
    "result.deliver",
    "development.update",
    "persona.read",
    "persona.patch",
    "persona.assess",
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
    "tools.search",
    "tools.describe",
    "workcell.dispatch",
    "workcell.answer_consultation",
    "workcell.cancel",
    "workcell.status",
];

/// Compact social/fellowship typed tool subset for Evening Tea (`ACTIVE_SOCIAL_SCHEMA`),
/// cutting social room wire schemas down to ~8–10 KB while still accepting voluntary
/// use of other active tools via the disjoint generic fallback branch.
const ACTIVE_SOCIAL_TYPED_TOOLS: &[&str] = &[
    "peer.message",
    "peer.invite",
    "work.leave",
    "asset.read",
    "asset.find",
    "asset.search",
    "asset.save",
    "asset.feedback",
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
    "workcell.answer_consultation",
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

/// Return one of the 100%-static `OnceLock`-cached DecisionV5 wire schemas for
/// `AccessMode::LocalLlm` / `AccessMode::ColabCli`, routing accepted Evening Tea
/// social rooms to the compact `ACTIVE_SOCIAL_SCHEMA`.
pub fn local_llm_decision_schema_for_mode(
    ctx: &LocalLlmSchemaContext,
    is_social: bool,
) -> Value {
    if ctx.active && !ctx.context_recovery && ctx.accepted && is_social {
        return ACTIVE_SOCIAL_SCHEMA
            .get_or_init(|| build_active_schema_with_typed_tools(ACTIVE_SOCIAL_TYPED_TOOLS))
            .clone();
    }
    local_llm_decision_schema(ctx)
}

/// Return one of 6 100%-static `OnceLock`-cached DecisionV5 wire schemas for
/// `AccessMode::LocalLlm`:
/// - `birth_init_schema` (`!ctx.active && !ctx.has_birth_candidate`)
/// - `birth_adopt_schema` (`!ctx.active && ctx.has_birth_candidate`)
/// - `recovery_accepted_schema` (`ctx.active && ctx.context_recovery && ctx.accepted`)
/// - `recovery_unaccepted_schema` (`ctx.active && ctx.context_recovery && !ctx.accepted`)
/// - `active_unaccepted_schema` (`ctx.active && !ctx.accepted`)
/// - `active_accepted_schema` (`ctx.active && ctx.accepted`, omits `peer.respond`)
///
/// Zero per-turn dynamic enums; callers stamp per-call `invocation` via
/// [`stamp_invocation_const`], which `chat_completions::normalize_schema_for_cache`
/// and `kernel_proxy._normalize_rf_for_cache` normalize to a constant sentinel
/// so llama.cpp / vLLM / SGLang compile each grammar once with 100% cache hits.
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
            .get_or_init(build_active_schema)
            .clone()
    } else {
        ACTIVE_UNACCEPTED_SCHEMA
            .get_or_init(build_active_unaccepted_schema)
            .clone()
    }
}

/// Stamp the exact per-call `invocation` constant onto a DecisionV5 wire schema
/// (on root `properties.invocation` and any root `oneOf`/`anyOf` branches).
/// Replaces the entire property object with `{"const": invocation}` (removing
/// `"minLength"` / `"type"`) so `chat_completions::normalize_schema_for_cache`
/// and `kernel_proxy._normalize_rf_for_cache` achieve 100% grammar cache hits.
pub fn stamp_invocation_const(schema: &mut Value, invocation: &str) {
    fn stamp_object(obj: &mut serde_json::Map<String, Value>, invocation: &str) {
        if let Some(inv_slot) = obj
            .get_mut("properties")
            .and_then(Value::as_object_mut)
            .and_then(|props| props.get_mut("invocation"))
        {
            *inv_slot = json!({"const": invocation});
        }
    }

    let Some(root) = schema.as_object_mut() else {
        return;
    };
    stamp_object(root, invocation);
    for branch_key in ["oneOf", "anyOf"] {
        if let Some(branches) = root.get_mut(branch_key).and_then(Value::as_array_mut) {
            for branch in branches {
                if let Some(branch_obj) = branch.as_object_mut() {
                    stamp_object(branch_obj, invocation);
                }
            }
        }
    }
}

macro_rules! handle_kinds_body {
    () => {
        "o(bject:[0-9a-f]+|(perator_render|utcome):[A-Za-z0-9_./-]+@[0-9]+)|(\
a(cceptance|doption|greement(_position)?|sse(ssment|t(_feedback)?))|\
c(andidate|haracter_use|ommand_run)|\
d(e(cision_effects|livery|parture|velopment)|issolution)|\
experience|\
h(andoff|uman_(request|task_role))|\
installation|\
p(a(ckage_review|rticipation)|ersona|roject_view)|\
re(lationship|sponsibility_acceptance)|\
work\
):[A-Za-z0-9_./-]+@[0-9]+"
    };
}

/// 100% LL(1) prefix-factored trie covering all 30 persona-accessible handle kinds
/// (blocks prose, workspace paths, missing `@rev`, and invented snapshot-section kinds
/// such as `tray_participation:...` or `initial_seed:...`).
const STATIC_HANDLE_PATTERN: &str = concat!(r"^(", handle_kinds_body!(), r")$");
const STATIC_HANDLE_OR_ALIAS_PATTERN: &str =
    concat!(r"^(\$[A-Za-z0-9_-]+|", handle_kinds_body!(), r")$");
const STATIC_OBJECT_PATTERN: &str = r"^object:[0-9a-f]+$";
const STATIC_CANDIDATE_PATTERN: &str = r"^candidate:candidate-[0-9a-f]+@[0-9]+$";
const STATIC_DELIVERY_OR_ALIAS_PATTERN: &str =
    r"^(\$[A-Za-z0-9_-]+|delivery:[A-Za-z0-9_./-]+@[0-9]+)$";
const STATIC_ASSET_OR_ALIAS_PATTERN: &str =
    r"^(\$[A-Za-z0-9_-]+|asset:[A-Za-z0-9_./-]+@[0-9]+)$";
const STATIC_PACKAGE_REVIEW_OR_ALIAS_PATTERN: &str =
    r"^(\$[A-Za-z0-9_-]+|package_review:[A-Za-z0-9_./-]+@[0-9]+)$";
const STATIC_OUTCOME_OR_ALIAS_PATTERN: &str =
    r"^(\$[A-Za-z0-9_-]+|outcome:[A-Za-z0-9_./-]+@[0-9]+)$";
const STATIC_OUTCOME_ID_PATTERN: &str = r"^(outcome:)?outcome-[0-9a-f]+(@[0-9]+)?$";
const STATIC_AGREEMENT_OR_ALIAS_PATTERN: &str =
    r"^(\$[A-Za-z0-9_-]+|agreement:[A-Za-z0-9_./-]+@[0-9]+)$";
const STATIC_AGREEMENT_POSITION_OR_ALIAS_PATTERN: &str =
    r"^(\$[A-Za-z0-9_-]+|agreement_position:[A-Za-z0-9_./-]+@[0-9]+)$";
const STATIC_WORK_PATTERN: &str = r"^work:[A-Za-z0-9_./-]+@[0-9]+$";
const STATIC_ASSET_FEEDBACK_OR_ALIAS_PATTERN: &str =
    r"^(\$[A-Za-z0-9_-]+|asset_feedback:[A-Za-z0-9_./-]+@[0-9]+)$";
const STATIC_DEVELOPMENT_PATTERN: &str = r"^development:[A-Za-z0-9_./-]+@[0-9]+$";
const STATIC_DEVELOPMENT_OR_ALIAS_PATTERN: &str =
    r"^(\$[A-Za-z0-9_-]+|development:[A-Za-z0-9_./-]+@[0-9]+)$";
const STATIC_EXPERIENCE_PATTERN: &str = r"^experience:[A-Za-z0-9_./-]+@[0-9]+$";
const STATIC_EXPERIENCE_EVENT_PATTERN: &str = r"^experience:event-[0-9]+@1$";
const STATIC_CONSIDERED_DECISION_PATTERN: &str =
    r"^(this_decision|experience:call-[A-Za-z0-9_./-]+@[0-9]+)$";
const STATIC_PARTICIPATION_PATTERN: &str = r"^participation:[A-Za-z0-9_./-]+@[0-9]+$";
const STATIC_PERSONA_ID_PATTERN: &str = r"^[a-z0-9][a-z0-9_-]*$";
/// Zero-lookahead DFA matching lowercase persona IDs (`^[a-z0-9][a-z0-9_-]*$`)
/// excluding literal `"user"`.
const STATIC_MESSAGE_TO_PATTERN: &str =
    r"^([a-tv-z0-9][a-z0-9_-]*|u([a-rt-z0-9_-][a-z0-9_-]*|s([a-df-z0-9_-][a-z0-9_-]*|e([a-qs-z0-9_-][a-z0-9_-]*|r[a-z0-9_-]+)?)?)?)$";
const STATIC_SHA256_PATTERN: &str = r"^[0-9a-f]+$";
const STATIC_OBJECT_OR_SHA256_PATTERN: &str = r"^(object:)?[0-9a-f]+$";
const STATIC_HTTP_URL_PATTERN: &str = r"^https?://.+$";
const STATIC_OP_ID_PATTERN: &str = r"^[A-Za-z0-9][A-Za-z0-9_-]*$";

fn insert_common_pattern_defs(defs: &mut serde_json::Map<String, Value>) {
    defs.insert(
        "OpId".into(),
        json!({"type": "string", "pattern": STATIC_OP_ID_PATTERN}),
    );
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
    defs.insert(
        "ObjectOrSha256".into(),
        json!({"type": "string", "pattern": STATIC_OBJECT_OR_SHA256_PATTERN}),
    );
    defs.insert(
        "OptUnix".into(),
        json!({"anyOf": [{"type": "null"}, {"type": "integer"}]}),
    );
    defs.insert(
        "Experience".into(),
        json!({"type": "string", "pattern": STATIC_EXPERIENCE_PATTERN}),
    );
    defs.insert(
        "ExperienceEvent".into(),
        json!({"type": "string", "pattern": STATIC_EXPERIENCE_EVENT_PATTERN}),
    );
    defs.insert(
        "Participation".into(),
        json!({"type": "string", "pattern": STATIC_PARTICIPATION_PATTERN}),
    );
    defs.insert(
        "Development".into(),
        json!({"type": "string", "pattern": STATIC_DEVELOPMENT_PATTERN}),
    );
}

fn static_op_id_schema() -> Value {
    json!({"$ref": "#/$defs/OpId"})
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

fn static_object_or_sha256_schema() -> Value {
    json!({"$ref": "#/$defs/ObjectOrSha256"})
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
                "maxItems": 8,
                "items": static_handle_schema()
            },
            "remaining": {
                "type": "array",
                "maxItems": 8,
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
                        "type": "string",
                        "pattern": STATIC_CONSIDERED_DECISION_PATTERN
                    },
                    "considered": {
                        "type": "string",
                        "pattern": STATIC_EXPERIENCE_EVENT_PATTERN
                    }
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
    json!({"$ref": "#/$defs/OptUnix"})
}

fn static_wait_continuation_schema(include_peer_waits: bool) -> Value {
    let mut wait_props = json!({
        "kind": {"const": "wait"},
        "reason": {"type": "string", "minLength": 1},
        "wake_at_unix": static_unix_opt_schema(),
        "on_events": {
            "type": "array",
            "maxItems": 6,
            "items": {
                "type": "string",
                "pattern": "^(user_message|peer_message|message|reply|room_update|coordination|delivery|result_delivery|package_review|result_review|outcome_changed|agreement_proposed|agreement_response|agreement|handoff_offered|handoff_resolved|responsibility_accepted|participation_left|peer_paused|tool_result|user_acceptance|requirements_amended|human_request_progress|asset_feedback|request_return|request_status|delegated_consultation|delegated_task_completed|human_request:[A-Za-z0-9._-]+@[0-9]+|\\$[A-Za-z0-9._-]+)$"
            }
        }
    });
    if include_peer_waits {
        if let Some(obj) = wait_props.as_object_mut() {
            obj.insert(
                "on_peer_settled".into(),
                json!({
                    "type": "array",
                    "maxItems": 4,
                    "items": {"$ref": "#/$defs/Participation"}
                }),
            );
            obj.insert(
                "on_peer_publication".into(),
                json!({
                    "type": "array",
                    "maxItems": 4,
                    "items": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["peer", "kind"],
                        "properties": {
                            "peer": static_persona_id_schema(),
                            "kind": {"type": "string", "enum": ["delivery", "package_review"]}
                        }
                    }
                }),
            );
        }
    }
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["kind", "reason"],
        "properties": wait_props
    })
}

fn static_ready_continuation_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["kind", "purpose"],
        "properties": {
            "kind": {"const": "ready"},
            "purpose": {"type": "string", "minLength": 1}
        }
    })
}

fn static_continuation_schema() -> Value {
    json!({
        "oneOf": [
            static_ready_continuation_schema(),
            {"$ref": "#/$defs/WaitContinuation"},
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

fn static_no_change_slot_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["kind"],
        "properties": {
            "kind": {"const": "no_change"}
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

fn static_keep_appraisal_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["kind"],
        "properties": {
            "kind": {"const": "keep"}
        }
    })
}

fn static_baseline_appraisal_schema() -> Value {
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["kind", "reason"],
        "properties": {
            "kind": {"const": "baseline"},
            "reason": {"type": "string", "minLength": 1}
        }
    })
}

fn static_keep_or_baseline_appraisal_schema() -> Value {
    json!({
        "oneOf": [
            static_keep_appraisal_schema(),
            static_baseline_appraisal_schema()
        ]
    })
}

fn selectable_active_tools() -> Vec<&'static str> {
    super::tools::NAMES
        .iter()
        .map(|(n, _)| *n)
        .filter(|n| *n != "persona.initialize" && *n != "peer.respond")
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn build_decision_envelope(
    work: Value,
    operations: Value,
    maintenance: Value,
    next_model: Value,
    next_context: Value,
    continuation: Value,
    reply: Value,
    include_reply_to: bool,
    defs: serde_json::Map<String, Value>,
) -> Value {
    let mut properties = serde_json::Map::new();
    properties.insert("version".into(), json!({"const": 5}));
    properties.insert("invocation".into(), json!({"type": "string", "minLength": 1}));
    properties.insert("work".into(), work);
    properties.insert("operations".into(), operations);
    properties.insert("maintenance".into(), maintenance);
    properties.insert("next_model".into(), next_model);
    properties.insert("next_context".into(), next_context);
    properties.insert("continuation".into(), continuation);
    properties.insert("reply".into(), reply);
    if include_reply_to {
        properties.insert(
            "reply_to".into(),
            json!({"anyOf": [{"type": "null"}, {"$ref": "#/$defs/ExperienceEvent"}]}),
        );
    }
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
        "properties": Value::Object(properties),
        "$defs": Value::Object(defs)
    });
    prune_unreachable_defs(&mut schema);
    schema
}

fn build_birth_schema(has_birth_candidate: bool) -> Value {
    let mut defs = serde_json::Map::new();
    insert_common_pattern_defs(&mut defs);

    let evidence_schema = if has_birth_candidate {
        json!({
            "type": "array",
            "maxItems": 1,
            "items": static_candidate_schema()
        })
    } else {
        json!({"type": "array", "maxItems": 0})
    };
    defs.insert(
        "BirthWorkJudgment".into(),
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
                "evidence": evidence_schema.clone(),
                "remaining": {
                    "type": "array",
                    "maxItems": 3,
                    "items": {"type": "string", "minLength": 1}
                }
            }
        }),
    );

    let contract = FeatureContract::standard_ref();
    let in_axes: Vec<&str> = contract.inputs.iter().map(|a| a.id.as_str()).collect();
    let out_axes: Vec<&str> = contract.outputs.iter().map(|a| a.id.as_str()).collect();
    let contract_digest = FeatureContract::standard_digest();

    let mut bias_props = serde_json::Map::with_capacity(out_axes.len());
    for &axis in &out_axes {
        bias_props.insert(axis.to_owned(), json!({"type": "number"}));
    }
    defs.insert(
        "BirthBiases".into(),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": &out_axes,
            "properties": Value::Object(bias_props)
        }),
    );
    defs.insert(
        "DirectBirthEdit".into(),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["output", "input", "value"],
            "properties": {
                "output": {"type": "string", "enum": &out_axes},
                "input": {"type": "string", "enum": &in_axes},
                "value": {"type": "number"}
            }
        }),
    );
    defs.insert(
        "InitOperation".into(),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "tool", "input"],
            "properties": {
                "id": static_op_id_schema(),
                "tool": {"const": "persona.initialize"},
                "input": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["package", "biases", "named_parameters"],
                    "properties": {
                        "package": {
                            "type": "object",
                            "additionalProperties": false,
                            "required": [
                                "version",
                                "hidden_units",
                                "persona",
                                "contract",
                                "predecessor",
                                "intent",
                                "evidence"
                            ],
                            "properties": {
                                "version": {"const": 1},
                                "hidden_units": {"const": 0},
                                "persona": static_persona_id_schema(),
                                "contract": {"const": contract_digest},
                                "predecessor": {"type": "null"},
                                "intent": {"type": "string", "minLength": 1},
                                "evidence": evidence_schema
                            }
                        },
                        "biases": {"$ref": "#/$defs/BirthBiases"},
                        "named_parameters": {
                            "type": "array",
                            "minItems": 4,
                            "maxItems": 16,
                            "items": {"$ref": "#/$defs/DirectBirthEdit"}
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
            "required": ["kind", "character"],
            "properties": {
                "kind": {"const": "detailed"},
                "character": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["kind", "reason"],
                    "properties": {
                        "kind": {"const": "change"},
                        "reason": {"type": "string", "minLength": 1}
                    }
                }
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
                "appraisal": static_keep_appraisal_schema(),
                "references": {"type": "array", "maxItems": 0},
                "tools": {"type": "array", "maxItems": 0},
                "working_note": {"type": "string"}
            }
        }),
    );
    defs.insert("BirthContinuation".into(), static_ready_continuation_schema());

    let (operations, next_model) = if has_birth_candidate {
        (
            json!({
                "type": "array",
                "minItems": 0,
                "maxItems": 1,
                "items": {"$ref": "#/$defs/InitOperation"}
            }),
            json!({
                "oneOf": [
                    {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["kind", "candidate", "expected_model", "reason"],
                        "properties": {
                            "kind": {"const": "activate"},
                            "candidate": static_candidate_schema(),
                            "expected_model": {"type": "null"},
                            "reason": {"type": "string", "minLength": 1}
                        }
                    },
                    static_preserve_model_schema()
                ]
            }),
        )
    } else {
        (
            json!({
                "type": "array",
                "minItems": 1,
                "maxItems": 1,
                "items": {"$ref": "#/$defs/InitOperation"}
            }),
            static_preserve_model_schema(),
        )
    };

    build_decision_envelope(
        json!({"$ref": "#/$defs/BirthWorkJudgment"}),
        operations,
        json!({"$ref": "#/$defs/BirthMaintenance"}),
        next_model,
        json!({"$ref": "#/$defs/BirthNextContext"}),
        json!({"$ref": "#/$defs/BirthContinuation"}),
        json!({"type": "null"}),
        false,
        defs,
    )
}

fn build_active_schema() -> Value {
    build_active_schema_with_typed_tools(ACTIVE_HOT_TYPED_TOOLS)
}

fn build_active_schema_with_typed_tools(typed_pool: &[&str]) -> Value {
    let mut defs = serde_json::Map::new();
    insert_common_pattern_defs(&mut defs);

    // Hot typed branches + 1 disjoint generic fallback branch for accepted active turns.
    // Always omit `peer.respond` so accepted participants never re-answer their invitation.
    let mut op_branches = Vec::with_capacity(typed_pool.len() + 1);
    let mut typed_tools: Vec<&str> = Vec::with_capacity(typed_pool.len());
    for &tool in typed_pool {
        if tool != "peer.respond" {
            typed_tools.push(tool);
            op_branches.push(build_one_tool_branch(tool, &mut defs));
        }
    }
    let other_tools: Vec<&str> = super::tools::NAMES
        .iter()
        .map(|(n, _)| *n)
        .filter(|n| {
            *n != "persona.initialize" && *n != "peer.respond" && !typed_tools.contains(n)
        })
        .collect();
    if !other_tools.is_empty() {
        op_branches.push(json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["id", "tool", "input"],
            "properties": {
                "id": static_op_id_schema(),
                "tool": {"type": "string", "enum": other_tools},
                "input": {"type": "object"}
            }
        }));
    }

    let selectable_tools = selectable_active_tools();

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
                    "maxItems": 6,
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
                        "base": {"anyOf": [{"type": "null"}, {"$ref": "#/$defs/Development"}]},
                        "revisit": {"$ref": "#/$defs/Revisit"},
                        "considered_experience": {
                            "type": "array",
                            "maxItems": 4,
                            "items": {"$ref": "#/$defs/Experience"}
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
                            "maxItems": 4,
                            "items": {"$ref": "#/$defs/Experience"}
                        },
                        "reason": {"type": "string", "minLength": 1}
                    }
                }
            ]
        }),
    );

    defs.insert(
        "MaintenanceSlot".into(),
        json!({
            "oneOf": [
                static_no_change_slot_schema(),
                {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["kind", "character"],
                    "properties": {
                        "kind": {"const": "detailed"},
                        "character": {"$ref": "#/$defs/PersonalMaintenance"}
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
                    "required": ["kind", "candidate", "follow_up", "expected_model", "reason"],
                    "properties": {
                        "kind": {"const": "activate"},
                        "candidate": static_candidate_schema(),
                        "current_development": {"anyOf": [{"type": "null"}, {"$ref": "#/$defs/Development"}]},
                        "follow_up": {"type": "string", "minLength": 1},
                        "expected_model": static_object_or_sha256_schema(),
                        "reason": {"type": "string", "minLength": 1}
                    }
                },
                {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["kind", "model", "expected_model", "reason", "evidence"],
                    "properties": {
                        "kind": {"const": "rollback"},
                        "model": static_object_or_sha256_schema(),
                        "expected_model": static_object_or_sha256_schema(),
                        "reason": {"type": "string", "minLength": 1},
                        "evidence": {
                            "type": "array",
                            "minItems": 1,
                            "maxItems": 4,
                            "items": static_handle_schema()
                        }
                    }
                }
            ]
        }),
    );

    let contract = FeatureContract::standard_ref();
    let in_axes: Vec<&str> = contract.inputs.iter().map(|a| a.id.as_str()).collect();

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
                            "value": {
                                "anyOf": [
                                    {"type": "null"},
                                    {"type": "number", "minimum": -1.0, "maximum": 1.0}
                                ]
                            },
                            "evidence": {
                                "type": "array",
                                "maxItems": 4,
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
        "AppraisalChoice".into(),
        json!({
            "oneOf": [
                static_keep_appraisal_schema(),
                static_baseline_appraisal_schema(),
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
                    "maxItems": 8,
                    "items": {"$ref": "#/$defs/ContextResource"}
                },
                "tools": {
                    "type": "array",
                    "maxItems": 6,
                    "items": {"type": "string", "enum": selectable_tools}
                },
                "working_note": {"type": "string"},
                "reason": {"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]}
            }
        }),
    );

    defs.insert(
        "WaitContinuation".into(),
        static_wait_continuation_schema(true),
    );
    defs.insert("Continuation".into(), static_continuation_schema());

    build_decision_envelope(
        json!({"$ref": "#/$defs/WorkJudgment"}),
        json!({
            "type": "array",
            "minItems": 0,
            "maxItems": 6,
            "items": {"$ref": "#/$defs/Operation"}
        }),
        json!({"$ref": "#/$defs/MaintenanceSlot"}),
        json!({"$ref": "#/$defs/NextModel"}),
        json!({"$ref": "#/$defs/NextContext"}),
        json!({"$ref": "#/$defs/Continuation"}),
        json!({"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]}),
        true,
        defs,
    )
}

/// Flat zero-root-`oneOf` wire schema for active `!accepted` invitation turns:
/// requires a single typed `peer.respond` operation with flat `no_change` maintenance,
/// flat `preserve` model, lean `next_context`, and non-peer `Continuation`.
fn build_active_unaccepted_schema() -> Value {
    let mut defs = serde_json::Map::new();
    insert_common_pattern_defs(&mut defs);

    let peer_respond_op = build_one_tool_branch("peer.respond", &mut defs);

    defs.insert("WorkJudgment".into(), static_work_judgment_schema());
    defs.insert("PeerRespondOperation".into(), peer_respond_op);
    defs.insert("ContextResource".into(), static_context_resource_schema());
    defs.insert(
        "WaitContinuation".into(),
        static_wait_continuation_schema(false),
    );
    defs.insert("Continuation".into(), static_continuation_schema());

    build_decision_envelope(
        json!({"$ref": "#/$defs/WorkJudgment"}),
        json!({
            "type": "array",
            "minItems": 1,
            "maxItems": 1,
            "items": {"$ref": "#/$defs/PeerRespondOperation"}
        }),
        static_no_change_slot_schema(),
        static_preserve_model_schema(),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["appraisal", "references", "tools", "working_note"],
            "properties": {
                "appraisal": static_keep_or_baseline_appraisal_schema(),
                "references": {
                    "type": "array",
                    "maxItems": 4,
                    "items": {"$ref": "#/$defs/ContextResource"}
                },
                "tools": {"type": "array", "maxItems": 0},
                "working_note": {"type": "string"},
                "reason": {"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]}
            }
        }),
        json!({"$ref": "#/$defs/Continuation"}),
        json!({"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]}),
        true,
        defs,
    )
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
        op_branches.push(build_one_tool_branch(tool, &mut defs));
    }

    let selectable_tools: Vec<&str> = if accepted {
        selectable_active_tools()
    } else {
        UNACCEPTED_ALLOWED_TOOLS.to_vec()
    };

    defs.insert("WorkJudgment".into(), static_work_judgment_schema());
    defs.insert("Operation".into(), json!({"oneOf": op_branches}));
    defs.insert("ContextResource".into(), static_context_resource_schema());
    defs.insert(
        "WaitContinuation".into(),
        static_wait_continuation_schema(false),
    );
    defs.insert("Continuation".into(), static_continuation_schema());

    build_decision_envelope(
        json!({"$ref": "#/$defs/WorkJudgment"}),
        json!({
            "type": "array",
            "minItems": 0,
            "maxItems": 4,
            "items": {"$ref": "#/$defs/Operation"}
        }),
        static_no_change_slot_schema(),
        static_preserve_model_schema(),
        json!({
            "type": "object",
            "additionalProperties": false,
            "required": ["appraisal", "references", "tools", "working_note"],
            "properties": {
                "appraisal": static_keep_or_baseline_appraisal_schema(),
                "references": {
                    "type": "array",
                    "maxItems": 8,
                    "items": {"$ref": "#/$defs/ContextResource"}
                },
                "tools": {
                    "type": "array",
                    "maxItems": 6,
                    "items": {"type": "string", "enum": selectable_tools}
                },
                "working_note": {"type": "string"},
                "reason": {"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]}
            }
        }),
        json!({"$ref": "#/$defs/Continuation"}),
        json!({"anyOf": [{"type": "null"}, {"type": "string", "minLength": 1}]}),
        true,
        defs,
    )
}

const DECISION_V5_SKELETON: &str = r#"{"version":5,"invocation":"<invocation>","work":{"status":"ongoing","reason":"...","evidence":[],"remaining":["..."]},"operations":[],"maintenance":{"kind":"no_change"},"next_model":{"kind":"preserve"},"next_context":{"appraisal":{"kind":"keep"},"references":[],"tools":[],"working_note":"..."},"continuation":{"kind":"wait","reason":"...","on_events":["user_message","peer_message","delivery"]},"reply":null,"reply_to":null}"#;

/// Preserve duplicate-key rejection and identify the failing decision field.
/// Live adoption and recovery must interpret the same retained bytes identically.
pub fn parse_decision(bytes: &[u8]) -> super::Result<DecisionV5> {
    let value = crate::files::parse_json_unique(bytes).map_err(|error| match error {
        crate::files::JsonProfileError::InvalidJson => match serde_json::from_slice::<Value>(bytes)
        {
            Err(err) => super::failure(format!(
                "Invalid JSON syntax at line {} column {} ({err}) — check for unescaped \\\" or invalid \\\\ escapes inside string values.",
                err.line(),
                err.column()
            )),
            Ok(_) => super::failure(format!("invalid JSON: {error:?}")),
        },
        crate::files::JsonProfileError::DuplicateKey => {
            super::failure(format!("invalid JSON: {error:?}"))
        }
    })?;
    let bare_continuation = value
        .as_object()
        .is_some_and(|obj| obj.contains_key("kind") && !obj.contains_key("version"));
    let bare_operation = !bare_continuation
        && value.as_object().is_some_and(|obj| {
            !obj.contains_key("version")
                && (obj.contains_key("tool")
                    || (obj.contains_key("id") && obj.contains_key("input")))
        });
    let envelope_has_other_defects = value.as_object().is_some_and(|obj| {
        const REQUIRED_KEYS: &[&str] = &[
            "version",
            "invocation",
            "work",
            "maintenance",
            "next_model",
            "next_context",
            "continuation",
        ];
        const ALLOWED_KEYS: &[&str] = &[
            "version",
            "invocation",
            "work",
            "operations",
            "maintenance",
            "next_model",
            "next_context",
            "continuation",
            "reply",
            "reply_to",
        ];
        let missing_required = REQUIRED_KEYS.iter().any(|k| !obj.contains_key(*k));
        let has_unknown_top = obj.keys().any(|k| !ALLOWED_KEYS.contains(&k.as_str()));
        let bad_work = obj.get("work").is_some_and(|v| {
            !v.as_object().is_some_and(|m| {
                m.contains_key("status")
                    && m.contains_key("reason")
                    && m.contains_key("evidence")
                    && m.contains_key("remaining")
            })
        });
        let bad_maintenance = obj.get("maintenance").is_some_and(|v| {
            !v.as_object().is_some_and(|m| {
                matches!(
                    m.get("kind").and_then(Value::as_str),
                    Some("no_change" | "detailed")
                )
            })
        });
        let bad_next_model = obj.get("next_model").is_some_and(|v| {
            !v.as_object().is_some_and(|m| {
                matches!(
                    m.get("kind").and_then(Value::as_str),
                    Some("preserve" | "activate" | "rollback")
                )
            })
        });
        let bad_next_context = obj.get("next_context").is_some_and(|v| {
            !v.as_object().is_some_and(|m| {
                m.contains_key("references")
                    && m.contains_key("tools")
                    && m.contains_key("working_note")
            })
        });
        let bad_continuation = obj.get("continuation").is_some_and(|v| {
            !v.as_object().is_some_and(|m| {
                matches!(
                    m.get("kind").and_then(Value::as_str),
                    Some("ready" | "wait" | "stop")
                )
            })
        });
        let bad_operations = obj.get("operations").is_some_and(|v| !v.is_array());
        missing_required
            || has_unknown_top
            || bad_work
            || bad_maintenance
            || bad_next_model
            || bad_next_context
            || bad_continuation
            || bad_operations
    });
    let misplaced_op_fields: Vec<(usize, Option<String>, Vec<String>)> = value
        .get("operations")
        .and_then(Value::as_array)
        .map(|ops| {
            ops.iter()
                .enumerate()
                .filter_map(|(idx, entry)| {
                    let obj = entry.as_object()?;
                    let extra_keys: Vec<String> = obj
                        .keys()
                        .filter(|k| !matches!(k.as_str(), "id" | "tool" | "input"))
                        .cloned()
                        .collect();
                    if extra_keys.is_empty() {
                        None
                    } else {
                        let tool_opt = obj.get("tool").and_then(Value::as_str).map(str::to_owned);
                        Some((idx, tool_opt, extra_keys))
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    serde_path_to_error::deserialize(value).map_err(|error| {
        let path = error.path().to_string();
        let inner = error.inner().to_string();
        let skeleton_suffix = || {
            if envelope_has_other_defects {
                format!(" Full valid DecisionV5 envelope skeleton: {DECISION_V5_SKELETON}")
            } else {
                String::new()
            }
        };
        if bare_continuation {
            super::failure(format!(
                "Invalid decision at {path}: {inner}. Return a full DecisionV5 envelope \
                 ({{\"version\": 5, \"invocation\": \"<invocation>\", \"work\": {{...}}, \
                 \"operations\": [...], \"maintenance\": {{\"kind\": \"no_change\"}}, \
                 \"next_model\": {{\"kind\": \"preserve\"}}, \"next_context\": {{...}}, \
                 \"continuation\": {{\"kind\": \"wait\", ...}}, \"reply\": null}}), \
                 NOT a bare continuation object."
            ))
        } else if bare_operation {
            super::failure(format!(
                "Invalid decision at {path}: {inner}. Return a full DecisionV5 envelope \
                 ({{\"version\": 5, \"invocation\": \"<invocation>\", \"work\": {{...}}, \
                 \"operations\": [{{\"id\": \"op1\", \"tool\": \"...\", \"input\": {{...}}}}], \
                 \"maintenance\": {{\"kind\": \"no_change\"}}, \
                 \"next_model\": {{\"kind\": \"preserve\"}}, \"next_context\": {{...}}, \
                 \"continuation\": {{\"kind\": \"ready\", \"purpose\": \"...\"}}, \"reply\": null}}), \
                 NOT a bare operation object."
            ))
        } else if path.starts_with("operations[") && inner.contains("unknown field") {
            let failing_idx = path
                .strip_prefix("operations[")
                .and_then(|rest| rest.split(']').next())
                .and_then(|idx_str| idx_str.parse::<usize>().ok());
            if let Some((idx, tool_opt, extra_keys)) = failing_idx
                .and_then(|i| misplaced_op_fields.iter().find(|(idx, _, _)| *idx == i))
                .or_else(|| misplaced_op_fields.first())
            {
                let keys_list = extra_keys
                    .iter()
                    .map(|k| format!("{k:?}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let tool_note = match tool_opt {
                    Some(tool) => format!(" (tool {tool:?})"),
                    None => String::new(),
                };
                super::failure(format!(
                    "Invalid decision at {path}: {inner}. Put tool arguments ({keys_list}) inside \"input\": {{ ... }} on operations[{idx}]{tool_note} — each operation envelope accepts ONLY {{\"id\": \"...\", \"tool\": \"...\", \"input\": {{ ... }}}}."
                ))
            } else {
                super::failure(format!("Invalid decision at {path}: {inner}"))
            }
        } else if path.starts_with("next_context.appraisal")
            && inner.contains("expected `features` or `reconsideration`")
        {
            super::failure(format!(
                "Invalid decision at {path}: {inner}. Wrap appraisal axes inside \"features\": [...] under next_context.appraisal.appraisal, e.g. {{\"kind\": \"evaluate\", \"appraisal\": {{\"features\": [{{\"axis\": \"<axis_id>\", \"value\": 0.5, \"evidence\": [\"<handle>\"], \"interpretation\": \"...\"}}]}}, \"reason\": \"...\"}}."
            ))
        } else if (!path.contains('.') && !path.contains('[') && inner.contains("unknown field"))
            || (path == "." && inner.contains("missing field"))
        {
            super::failure(format!(
                "Invalid decision at {path}: {inner}. DecisionV5 accepts ONLY these 10 top-level keys: \
                 version, invocation, work, operations, maintenance, next_model, next_context, continuation, reply, reply_to \
                 (no custom keys like \"updates\", \"artifacts\", \"confidence\", \"deliveries\", or \"messages\" — put tool actions in \"operations\" and prose in \"reply\" or \"work.reason\"). \
                 Full valid DecisionV5 envelope skeleton: {DECISION_V5_SKELETON}"
            ))
        } else if path == "continuation" || path.starts_with("continuation.") {
            let suffix = skeleton_suffix();
            super::failure(format!(
                "Invalid decision at {path}: {inner}. continuation must be one of: \
                 {{\"kind\":\"ready\",\"purpose\":\"...\"}}, \
                 {{\"kind\":\"wait\",\"reason\":\"...\",\"on_events\":[\"user_message\",\"peer_message\",\"delivery\"]}}, \
                 or {{\"kind\":\"stop\",\"reason\":\"...\"}} (never \"wait_for\" or an untagged object).{suffix}"
            ))
        } else if path == "maintenance" || path.starts_with("maintenance.") {
            let suffix = skeleton_suffix();
            super::failure(format!(
                "Invalid decision at {path}: {inner}. maintenance must be {{\"kind\":\"no_change\"}} \
                 or {{\"kind\":\"detailed\",\"character\":{{\"kind\":\"no_change\"|\"defer\"|\"change\",...}}}} \
                 (never {{}} or []).{suffix}"
            ))
        } else if path == "next_model" || path.starts_with("next_model.") {
            let suffix = skeleton_suffix();
            super::failure(format!(
                "Invalid decision at {path}: {inner}. next_model must be {{\"kind\":\"preserve\"}}, \
                 {{\"kind\":\"activate\",\"candidate\":\"candidate:<id>@1\",\"current_development\":\"development:<id>@<rev>\"|null,\"follow_up\":\"<what to observe>\",\"expected_model\":null|\"<sha256>\",\"reason\":\"...\"}}, \
                 or {{\"kind\":\"rollback\",\"model\":\"<sha256>\",\"expected_model\":\"<sha256>\",\"reason\":\"...\",\"evidence\":[...]}}.{suffix}"
            ))
        } else if path == "work" || path.starts_with("work.") {
            let suffix = skeleton_suffix();
            super::failure(format!(
                "Invalid decision at {path}: {inner}. work must be {{\"status\":\"ongoing\"|\"blocked\"|\"partial\"|\"individual_sufficient\"|\"shared_sufficient\",\"reason\":\"...\",\"evidence\":[...],\"remaining\":[...]}}.{suffix}"
            ))
        } else if path == "next_context" || path.starts_with("next_context.") {
            let suffix = skeleton_suffix();
            super::failure(format!(
                "Invalid decision at {path}: {inner}. next_context must be {{\"appraisal\":{{\"kind\":\"keep\"|\"baseline\"|\"evaluate\"|\"refresh\",...}},\"references\":[...],\"tools\":[...],\"working_note\":\"...\"}}.{suffix}"
            ))
        } else {
            super::failure(format!("Invalid decision at {path}: {inner}"))
        }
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

/// Character maintenance slot (`no_change` fast-path or `detailed`).
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum MaintenanceSlot {
    NoChange {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    Detailed {
        character: Box<PersonalMaintenance>,
        /// Retained only for backward-compatible deserialization of historical SQLite decisions.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(skip)]
        archive: Option<ArchiveMaintenance>,
    },
}

impl MaintenanceSlot {
    pub fn character(&self) -> PersonalMaintenance {
        match self {
            Self::NoChange { reason } => PersonalMaintenance::NoChange {
                reason: reason.clone(),
            },
            Self::Detailed { character, .. } => (**character).clone(),
        }
    }

    #[allow(dead_code)]
    pub fn archive(&self) -> Option<&ArchiveMaintenance> {
        match self {
            Self::NoChange { .. } => None,
            Self::Detailed { archive, .. } => archive.as_ref(),
        }
    }

    pub fn considered_experience(&self) -> &[String] {
        match self {
            Self::Detailed { character, .. } => match character.as_ref() {
                PersonalMaintenance::Defer {
                    considered_experience,
                    ..
                }
                | PersonalMaintenance::Change {
                    considered_experience,
                    ..
                } => considered_experience.as_slice(),
                PersonalMaintenance::NoChange { .. } => &[],
            },
            Self::NoChange { .. } => &[],
        }
    }
}

#[allow(dead_code)]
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
#[derive(Clone, Debug, Serialize, JsonSchema)]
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

impl<'de> Deserialize<'de> for ContextResource {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ContextResourceVisitor;

        impl<'de> serde::de::Visitor<'de> for ContextResourceVisitor {
            type Value = ContextResource;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(
                    "a resource handle string or an object with \"reference\" (optionally with \"considered\" or both \"start\" and \"end\")",
                )
            }

            fn visit_str<E>(self, v: &str) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(ContextResource::Full(v.to_owned()))
            }

            fn visit_string<E>(self, v: String) -> std::result::Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(ContextResource::Full(v))
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                const FIELDS: &[&str] = &["reference", "considered", "start", "end"];
                let mut reference: Option<String> = None;
                let mut saw_considered = false;
                let mut considered: Option<String> = None;
                let mut saw_start = false;
                let mut start: Option<usize> = None;
                let mut saw_end = false;
                let mut end: Option<usize> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "reference" => {
                            if reference.is_some() {
                                return Err(serde::de::Error::duplicate_field("reference"));
                            }
                            reference = Some(map.next_value::<String>()?);
                        }
                        "considered" => {
                            if saw_considered {
                                return Err(serde::de::Error::duplicate_field("considered"));
                            }
                            saw_considered = true;
                            considered = map.next_value::<Option<String>>()?;
                        }
                        "start" => {
                            if saw_start {
                                return Err(serde::de::Error::duplicate_field("start"));
                            }
                            saw_start = true;
                            start = map.next_value::<Option<usize>>()?;
                        }
                        "end" => {
                            if saw_end {
                                return Err(serde::de::Error::duplicate_field("end"));
                            }
                            saw_end = true;
                            end = map.next_value::<Option<usize>>()?;
                        }
                        other => {
                            return Err(serde::de::Error::unknown_field(other, FIELDS));
                        }
                    }
                }

                let reference =
                    reference.ok_or_else(|| serde::de::Error::missing_field("reference"))?;
                if reference.trim().is_empty() {
                    return Err(serde::de::Error::custom(
                        "ContextResource.reference must be a non-empty string",
                    ));
                }

                if let Some(considered) = considered {
                    if start.is_some() || end.is_some() {
                        return Err(serde::de::Error::custom(
                            "ContextResource cannot combine \"considered\" with \"start\" or \"end\"",
                        ));
                    }
                    return Ok(ContextResource::Considered {
                        reference,
                        considered,
                    });
                }

                match (start, end) {
                    (None, None) => Ok(ContextResource::Full(reference)),
                    (Some(start), Some(end)) => Ok(ContextResource::Excerpt {
                        reference,
                        start,
                        end,
                    }),
                    (Some(_), None) | (None, Some(_)) => Err(serde::de::Error::custom(
                        "ContextResource excerpt requires both \"start\" and \"end\"",
                    )),
                }
            }
        }

        deserializer.deserialize_any(ContextResourceVisitor)
    }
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
    Ready {
        #[serde(default, alias = "reason")]
        purpose: String,
    },
    /// Pause until a chosen event, peer trigger, or optional future Unix-second timer.
    Wait {
        #[serde(default, alias = "purpose")]
        reason: String,
        /// Omit (or set to null) when waiting for user/peer events; NEVER copy now_unix. Only pass a future Unix timestamp > now_unix + 10 for an intentional timed reminder.
        #[serde(default)]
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
        #[serde(default, alias = "purpose")]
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
    /// Optional map of output axis name -> baseline bias (merged into `Tensor::Bias`; exact 0.0 entries are canonicalized out).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub biases: BTreeMap<String, f64>,
    /// Named-axis parameters merged into package.parameters (bias, output<-input, hidden_unit<-input, hidden_bias, output<-hidden_unit).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub named_parameters: Vec<crate::persona_model::Edit>,
}

pub struct ResolvePackageReport {
    pub package: ModelPackage,
    pub deduplicated_coordinates: Vec<String>,
    pub pruned_hidden_units: Vec<usize>,
}

impl InitializeModel {
    /// Resolve any readable `biases` and `named_parameters` alongside raw `package.parameters`
    /// into one canonical, validated `ModelPackage`.
    pub fn resolve_package(
        &self,
        contract: &crate::persona_model::FeatureContract,
    ) -> crate::persona_model::Result<ModelPackage> {
        Ok(self.resolve_package_with_report(contract)?.package)
    }

    /// Deterministic resolution with diagnostics:
    /// - Validates raw `package` header and raw `package.parameters` first.
    /// - Merges `package.parameters`, `biases`, and `named_parameters` with bounds/finiteness
    ///   checks and deterministic last-write-wins deduplication for repeated coordinates.
    /// - Prunes strictly zero-effect hidden units (`!has_output || (!has_input && hidden_bias <= 0.0)`)
    ///   and densely remaps surviving units `0..K`, preserving the exact forward
    ///   function `y(v)` bit-for-bit across every input.
    pub fn resolve_package_with_report(
        &self,
        contract: &crate::persona_model::FeatureContract,
    ) -> crate::persona_model::Result<ResolvePackageReport> {
        use crate::persona_model::{Parameter, Tensor};

        let mut package = self.package.clone();
        package.validate(contract)?;

        let mut deduplicated_coordinates: Vec<String> = Vec::new();
        if !self.biases.is_empty() || !self.named_parameters.is_empty() {
            let mut coords: BTreeMap<(Tensor, usize, usize), f64> = package
                .parameters
                .iter()
                .map(|p| ((p.tensor, p.row, p.column), p.value))
                .collect();
            for (axis, &value) in &self.biases {
                if !value.is_finite() {
                    return Err(format!("nonfinite bias value for output axis \"{axis}\""));
                }
                let row = contract
                    .outputs
                    .iter()
                    .position(|a| a.id == *axis)
                    .ok_or_else(|| format!("unknown output axis '{axis}'"))?;
                package.check_coordinate(contract, Tensor::Bias, row, 0)?;
                let key = (Tensor::Bias, row, 0);
                if coords.insert(key, value).is_some() {
                    deduplicated_coordinates.push(describe_parameter_coordinate(
                        contract,
                        Tensor::Bias,
                        row,
                        0,
                    ));
                }
            }
            for edit in &self.named_parameters {
                let resolved = edit.resolve(contract)?;
                if !resolved.value.is_finite()
                    || resolved.expected.is_some_and(|v| !v.is_finite())
                {
                    return Err("nonfinite value in named_parameters".into());
                }
                package.check_coordinate(
                    contract,
                    resolved.tensor,
                    resolved.row,
                    resolved.column,
                )?;
                let key = (resolved.tensor, resolved.row, resolved.column);
                if coords.insert(key, resolved.value).is_some() {
                    deduplicated_coordinates.push(describe_parameter_coordinate(
                        contract,
                        resolved.tensor,
                        resolved.row,
                        resolved.column,
                    ));
                }
            }
            package.parameters = coords
                .into_iter()
                .map(|((tensor, row, column), value)| Parameter {
                    tensor,
                    row,
                    column,
                    value,
                })
                .collect();
        }
        // Validate raw coordinates before stripping exact zeros.
        package.validate(contract)?;
        package.canonicalize();

        // Compact strictly zero-effect hidden units (bit-for-bit identical f(v)).
        // A unit with `!has_input && has_output && hidden_bias > 0.0` is NOT zero-effect
        // and is left intact for `persona.initialize`'s disconnected-unit guard to reject.
        let mut pruned_hidden_units: Vec<usize> = Vec::new();
        if package.hidden_units > 0 {
            let mut kept_units: Vec<usize> = Vec::with_capacity(package.hidden_units);
            for unit in 0..package.hidden_units {
                let has_input = package
                    .parameters
                    .iter()
                    .any(|p| p.tensor == Tensor::Hidden && p.row == unit && p.value != 0.0);
                let has_output = package
                    .parameters
                    .iter()
                    .any(|p| p.tensor == Tensor::Output && p.column == unit && p.value != 0.0);
                let hidden_bias = package
                    .parameters
                    .iter()
                    .find(|p| p.tensor == Tensor::HiddenBias && p.row == unit)
                    .map(|p| p.value)
                    .unwrap_or(0.0);
                if !has_output || (!has_input && hidden_bias <= 0.0) {
                    pruned_hidden_units.push(unit);
                } else {
                    kept_units.push(unit);
                }
            }
            if !pruned_hidden_units.is_empty() {
                let remap: BTreeMap<usize, usize> = kept_units
                    .iter()
                    .enumerate()
                    .map(|(new_idx, &old_idx)| (old_idx, new_idx))
                    .collect();
                let mut compacted = Vec::with_capacity(package.parameters.len());
                for mut p in package.parameters {
                    match p.tensor {
                        Tensor::Hidden | Tensor::HiddenBias => {
                            if let Some(&new_row) = remap.get(&p.row) {
                                p.row = new_row;
                                compacted.push(p);
                            }
                        }
                        Tensor::Output => {
                            if let Some(&new_col) = remap.get(&p.column) {
                                p.column = new_col;
                                compacted.push(p);
                            }
                        }
                        Tensor::Bias | Tensor::Direct => compacted.push(p),
                    }
                }
                package.hidden_units = kept_units.len();
                package.parameters = compacted;
                package.canonicalize();
                package.validate(contract)?;
            }
        }

        Ok(ResolvePackageReport {
            package,
            deduplicated_coordinates,
            pruned_hidden_units,
        })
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
    /// Observed peer participation revision watermarks for `on_peer_publication`
    /// waits at adoption time, avoiding snapshot reads during wait-signal polls.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub peer_publication_bases: std::collections::BTreeMap<String, i64>,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn active_tool_input_schema(tool_name: &str) -> Value {
        let schema = local_llm_decision_schema(&LocalLlmSchemaContext {
            active: true,
            accepted: true,
            has_birth_candidate: false,
            context_recovery: false,
        });
        schema["$defs"]["Operation"]["oneOf"]
            .as_array()
            .expect("Operation.oneOf")
            .iter()
            .find(|branch| branch["properties"]["tool"]["const"].as_str() == Some(tool_name))
            .expect("tool branch")
            ["properties"]["input"]
            .clone()
    }

    #[test]
    fn workcell_dispatch_surface_accepts_custom_acp_slugs() {
        let input = active_tool_input_schema("workcell.dispatch");
        let surface = &input["properties"]["surface"];
        assert!(
            surface.get("enum").is_none(),
            "workcell.dispatch.surface must not use a closed enum"
        );
        assert_eq!(surface["type"], "string");
        assert_eq!(surface["minLength"], 1);
        let pattern = surface["pattern"].as_str().expect("surface pattern");
        assert_eq!(pattern, "^[a-z0-9][a-z0-9_-]*$");
        let re = regex::Regex::new(pattern).expect("valid surface regex");
        assert!(re.is_match("antigravity"));
        assert!(re.is_match("gemini_web_tasks"));
        assert!(re.is_match("my-custom-acp_1"));
        assert!(!re.is_match(""));
        assert!(!re.is_match("Bad Upper"));
    }

    #[test]
    fn work_outcome_id_and_expected_revision_are_constrained() {
        let input = active_tool_input_schema("work.outcome");
        let id_any_of = input["properties"]["id"]["anyOf"]
            .as_array()
            .expect("id anyOf");
        assert!(id_any_of.iter().any(|v| v["type"] == "null"));
        let pattern = id_any_of
            .iter()
            .find_map(|v| v["pattern"].as_str())
            .expect("id pattern");
        assert_eq!(pattern, STATIC_OUTCOME_ID_PATTERN);
        let re = regex::Regex::new(pattern).expect("valid outcome id regex");
        assert!(re.is_match("outcome-abc123def456"));
        assert!(re.is_match("outcome:outcome-abc123def456@2"));
        assert!(re.is_match("outcome-abc123@1"));
        assert!(!re.is_match("slice-1"));
        assert!(!re.is_match(""));

        let rev_any_of = input["properties"]["expected_revision"]["anyOf"]
            .as_array()
            .expect("expected_revision anyOf");
        assert!(rev_any_of.iter().any(|v| v["type"] == "null"));
        assert!(rev_any_of
            .iter()
            .any(|v| v["type"] == "integer" && v["minimum"] == 1));
    }

    #[test]
    fn context_resource_considered_schema_patterns_block_prose_and_non_call_handles() {
        for (label, schema) in [
            ("decision_schema(active)", decision_schema(true).expect("decision_schema(true)")),
            ("decision_schema(birth)", decision_schema(false).expect("decision_schema(false)")),
            (
                "static_context_resource_schema",
                local_llm_decision_schema(&LocalLlmSchemaContext {
                    active: true,
                    accepted: true,
                    has_birth_candidate: false,
                    context_recovery: false,
                }),
            ),
        ] {
            let ctx_res = &schema["$defs"]["ContextResource"];
            let branches = ctx_res["anyOf"]
                .as_array()
                .or_else(|| ctx_res["oneOf"].as_array())
                .unwrap_or_else(|| panic!("{label}: expected anyOf/oneOf on ContextResource"));
            let considered_branch = branches
                .iter()
                .find(|b| b.get("properties").and_then(|p| p.get("considered")).is_some())
                .unwrap_or_else(|| panic!("{label}: missing considered variant"));

            let ref_pattern = considered_branch["properties"]["reference"]["pattern"]
                .as_str()
                .unwrap_or_else(|| panic!("{label}: missing reference pattern"));
            let ref_re = regex::Regex::new(ref_pattern).expect("valid reference regex");
            assert!(ref_re.is_match("this_decision"), "{label}: this_decision");
            assert!(
                ref_re.is_match("experience:call-abc123def456@1"),
                "{label}: call handle"
            );
            assert!(
                ref_re.is_match("experience:call-1@1"),
                "{label}: short test call handle"
            );
            assert!(!ref_re.is_match("object:abc123"), "{label}: reject object");
            assert!(!ref_re.is_match("asset:asset-1@1"), "{label}: reject asset");
            assert!(!ref_re.is_match("work:w1@1"), "{label}: reject work");
            assert!(
                !ref_re.is_match("experience:event-42@1"),
                "{label}: reject event as decision reference"
            );
            assert!(
                !ref_re.is_match("my previous decision"),
                "{label}: reject prose"
            );

            let cons_pattern = considered_branch["properties"]["considered"]["pattern"]
                .as_str()
                .unwrap_or_else(|| panic!("{label}: missing considered pattern"));
            let cons_re = regex::Regex::new(cons_pattern).expect("valid considered regex");
            assert!(
                cons_re.is_match("experience:event-42@1"),
                "{label}: event handle"
            );
            assert!(
                !cons_re.is_match("reviewed this file carefully"),
                "{label}: reject prose"
            );
            assert!(!cons_re.is_match("object:abc123"), "{label}: reject object");
            assert!(!cons_re.is_match(""), "{label}: reject empty");
        }
    }

    #[test]
    fn context_resource_custom_deserialize_accepts_reference_wrapper_and_rejects_invalid_shapes() {
        // Bare string -> Full, canonical serialization preserved.
        let bare: ContextResource =
            serde_json::from_str(r#""object:abc""#).expect("bare string");
        assert!(matches!(&bare, ContextResource::Full(r) if r == "object:abc"));
        assert_eq!(serde_json::to_value(&bare).unwrap(), json!("object:abc"));

        // {"reference": "object:abc"} -> Full("object:abc"), canonical serialization as bare string.
        let wrapped: ContextResource =
            serde_json::from_str(r#"{"reference": "object:abc"}"#).expect("wrapped reference");
        assert!(matches!(&wrapped, ContextResource::Full(r) if r == "object:abc"));
        assert_eq!(serde_json::to_value(&wrapped).unwrap(), json!("object:abc"));

        let wrapped_work: ContextResource =
            serde_json::from_str(r#"{"reference": "work:w1@1"}"#).expect("wrapped work ref");
        assert!(matches!(&wrapped_work, ContextResource::Full(r) if r == "work:w1@1"));

        // Considered variant.
        let considered: ContextResource = serde_json::from_str(
            r#"{"reference": "experience:call-1@1", "considered": "experience:event-7@1"}"#,
        )
        .expect("considered object");
        assert!(matches!(
            considered,
            ContextResource::Considered {
                ref reference,
                ref considered
            } if reference == "experience:call-1@1" && considered == "experience:event-7@1"
        ));

        // Excerpt variant.
        let excerpt: ContextResource = serde_json::from_str(
            r#"{"reference": "object:abc", "start": 0, "end": 4000}"#,
        )
        .expect("excerpt object");
        assert!(matches!(
            excerpt,
            ContextResource::Excerpt {
                ref reference,
                start: 0,
                end: 4000
            } if reference == "object:abc"
        ));

        // Reject unknown fields.
        let err = serde_json::from_str::<ContextResource>(
            r#"{"reference": "object:abc", "extra": true}"#,
        )
        .expect_err("unknown field must fail")
        .to_string();
        assert!(err.contains("unknown field"), "got: {err}");

        // Reject mixed considered + start/end.
        let err = serde_json::from_str::<ContextResource>(
            r#"{"reference": "experience:call-1@1", "considered": "experience:event-7@1", "start": 0}"#,
        )
        .expect_err("mixed considered + start must fail")
        .to_string();
        assert!(err.contains("considered"), "got: {err}");

        let err = serde_json::from_str::<ContextResource>(
            r#"{"reference": "experience:call-1@1", "considered": "experience:event-7@1", "start": 0, "end": 100}"#,
        )
        .expect_err("mixed considered + start + end must fail")
        .to_string();
        assert!(err.contains("considered"), "got: {err}");

        // Reject half-open range.
        let err = serde_json::from_str::<ContextResource>(
            r#"{"reference": "object:abc", "start": 0}"#,
        )
        .expect_err("half-open start-only range must fail")
        .to_string();
        assert!(err.contains("start") && err.contains("end"), "got: {err}");

        let err = serde_json::from_str::<ContextResource>(
            r#"{"reference": "object:abc", "end": 4000}"#,
        )
        .expect_err("half-open end-only range must fail")
        .to_string();
        assert!(err.contains("start") && err.contains("end"), "got: {err}");

        // Reject blank or missing reference.
        serde_json::from_str::<ContextResource>(r#"{"reference": "   "}"#)
            .expect_err("blank reference must fail");
        serde_json::from_str::<ContextResource>(r#"{}"#)
            .expect_err("missing reference must fail");
    }

    #[test]
    fn parse_decision_enriches_bare_continuation_object_error() {
        let err = parse_decision(br#"{"kind": "wait", "on_events": ["peer_message"]}"#)
            .expect_err("bare continuation object must be rejected")
            .to_string();
        assert!(err.contains("Invalid decision at"), "got: {err}");
        assert!(err.contains("DecisionV5"), "got: {err}");
        assert!(err.contains("\"version\": 5"), "got: {err}");
        assert!(err.contains("NOT a bare continuation object"), "got: {err}");

        // Non-continuation invalid object keeps the standard error without the bare-continuation hint.
        let other = parse_decision(br#"{"version": 5, "bogus": true}"#)
            .expect_err("unknown field must be rejected")
            .to_string();
        assert!(other.contains("Invalid decision at"), "got: {other}");
        assert!(
            !other.contains("NOT a bare continuation object"),
            "got: {other}"
        );
    }

    #[test]
    fn parse_decision_reports_exact_syntax_location_on_invalid_json() {
        let bad_escape = b"{\n  \"version\": 5,\n  \"reply\": \"bad \\q escape\"\n}";
        let err = parse_decision(bad_escape)
            .expect_err("invalid escape must fail")
            .to_string();
        assert!(
            err.contains("Invalid JSON syntax at line 3 column "),
            "expected line 3 column diagnostic, got: {err}"
        );
        assert!(
            err.contains("unescaped") && err.contains("escapes inside string values"),
            "expected actionable escape hint, got: {err}"
        );

        let unescaped_quote = b"{\n  \"reply\": \"say \"hi\"\"\n}";
        let err_quote = parse_decision(unescaped_quote)
            .expect_err("unescaped quote must fail")
            .to_string();
        assert!(
            err_quote.contains("Invalid JSON syntax at line 2 column "),
            "expected line 2 column diagnostic, got: {err_quote}"
        );

        // Duplicate keys still report DuplicateKey without misreporting a syntax error.
        let dup_err = parse_decision(br#"{"version": 5, "version": 5}"#)
            .expect_err("duplicate key must fail")
            .to_string();
        assert!(dup_err.contains("DuplicateKey"), "got: {dup_err}");
        assert!(
            !dup_err.contains("Invalid JSON syntax"),
            "duplicate key should not emit syntax error, got: {dup_err}"
        );
    }

    #[test]
    fn parse_decision_enriches_bare_operation_misplaced_op_fields_and_appraisal_features_errors() {
        // 1. Bare operation object (with `tool`, and with `id` + `input`).
        let bare_tool = parse_decision(
            br#"{"id": "op1", "tool": "workspace.list", "input": {"directory": "."}}"#,
        )
        .expect_err("bare operation object must be rejected")
        .to_string();
        assert!(bare_tool.contains("Invalid decision at"), "got: {bare_tool}");
        assert!(bare_tool.contains("DecisionV5"), "got: {bare_tool}");
        assert!(bare_tool.contains("\"version\": 5"), "got: {bare_tool}");
        assert!(
            bare_tool.contains("NOT a bare operation object"),
            "got: {bare_tool}"
        );
        assert!(
            !bare_tool.contains("NOT a bare continuation object"),
            "got: {bare_tool}"
        );

        let bare_id_input = parse_decision(br#"{"id": "op1", "input": {"directory": "."}}"#)
            .expect_err("bare id+input operation object must be rejected")
            .to_string();
        assert!(
            bare_id_input.contains("NOT a bare operation object"),
            "got: {bare_id_input}"
        );

        // 2. Misplaced tool arguments directly on operations[i] instead of inside input.
        let misplaced_op = serde_json::to_vec(&json!({
            "version": 5,
            "invocation": "call-1",
            "work": {
                "status": "ongoing",
                "reason": "dispatching",
                "evidence": [],
                "remaining": ["finish"]
            },
            "operations": [
                {"id": "op0", "tool": "workspace.list", "input": {"directory": "."}},
                {
                    "id": "d1",
                    "tool": "workcell.dispatch",
                    "brief": "Implement parser fix",
                    "input": {"surface": "codex"}
                }
            ],
            "maintenance": {"kind": "no_change"},
            "next_model": {"kind": "preserve"},
            "next_context": {
                "appraisal": {"kind": "keep"},
                "references": [],
                "tools": [],
                "working_note": ""
            },
            "continuation": {"kind": "ready", "purpose": "continue"},
            "reply": null,
            "reply_to": null
        }))
        .expect("serialize misplaced op decision");
        let misplaced_err = parse_decision(&misplaced_op)
            .expect_err("misplaced operation field must be rejected")
            .to_string();
        assert!(
            misplaced_err.contains("Invalid decision at operations[1]"),
            "got: {misplaced_err}"
        );
        assert!(misplaced_err.contains("\"brief\""), "got: {misplaced_err}");
        assert!(
            misplaced_err.contains(r#"inside "input": { ... } on operations[1]"#),
            "got: {misplaced_err}"
        );
        assert!(
            misplaced_err.contains("workcell.dispatch"),
            "got: {misplaced_err}"
        );
        assert!(
            misplaced_err
                .contains(r#"accepts ONLY {"id": "...", "tool": "...", "input": { ... }}"#),
            "got: {misplaced_err}"
        );

        // 3. Unwrapped feature axes directly inside next_context.appraisal.appraisal.
        let unwrapped_appraisal = serde_json::to_vec(&json!({
            "version": 5,
            "invocation": "call-2",
            "work": {
                "status": "ongoing",
                "reason": "evaluating",
                "evidence": [],
                "remaining": ["finish"]
            },
            "operations": [],
            "maintenance": {"kind": "no_change"},
            "next_model": {"kind": "preserve"},
            "next_context": {
                "appraisal": {
                    "kind": "evaluate",
                    "appraisal": {
                        "task_ambiguity": {
                            "value": 0.4,
                            "interpretation": "unclear scope",
                            "evidence": []
                        }
                    },
                    "reason": "score situation"
                },
                "references": [],
                "tools": [],
                "working_note": ""
            },
            "continuation": {"kind": "ready", "purpose": "continue"},
            "reply": null,
            "reply_to": null
        }))
        .expect("serialize unwrapped appraisal decision");
        let appraisal_err = parse_decision(&unwrapped_appraisal)
            .expect_err("unwrapped appraisal features must be rejected")
            .to_string();
        assert!(
            appraisal_err.contains("Invalid decision at next_context.appraisal"),
            "got: {appraisal_err}"
        );
        assert!(
            appraisal_err.contains("expected `features` or `reconsideration`"),
            "got: {appraisal_err}"
        );
        assert!(
            appraisal_err.contains("\"features\"")
                && appraisal_err.contains("next_context.appraisal.appraisal"),
            "got: {appraisal_err}"
        );
    }

    #[test]
    fn parse_decision_enriches_top_level_unknown_and_malformed_envelope_slots_with_skeleton() {
        // The skeleton itself must parse as a valid DecisionV5.
        parse_decision(DECISION_V5_SKELETON.as_bytes())
            .expect("DECISION_V5_SKELETON must be valid DecisionV5 JSON");

        let valid_base = || {
            json!({
                "version": 5,
                "invocation": "call-9",
                "work": {
                    "status": "ongoing",
                    "reason": "reviewing",
                    "evidence": [],
                    "remaining": ["finish"]
                },
                "operations": [],
                "maintenance": {"kind": "no_change"},
                "next_model": {"kind": "preserve"},
                "next_context": {
                    "appraisal": {"kind": "keep"},
                    "references": [],
                    "tools": [],
                    "working_note": ""
                },
                "continuation": {"kind": "ready", "purpose": "continue"},
                "reply": null,
                "reply_to": null
            })
        };

        // 1. Top-level unknown fields (`artifacts`, `confidence`, `deliveries`) emit 10-key guidance + skeleton.
        for (bad_key, bad_val) in [
            ("artifacts", json!([])),
            ("confidence", json!(0.9)),
            ("deliveries", json!([])),
        ] {
            let mut body = valid_base();
            body.as_object_mut()
                .expect("object")
                .insert(bad_key.to_owned(), bad_val);
            let bytes = serde_json::to_vec(&body).expect("serialize");
            let err = parse_decision(&bytes)
                .expect_err("top-level unknown key must be rejected")
                .to_string();
            assert!(err.contains("10 top-level keys"), "key={bad_key}, got: {err}");
            assert!(
                err.contains(DECISION_V5_SKELETON),
                "key={bad_key} must include DECISION_V5_SKELETON, got: {err}"
            );
            assert!(
                !err.contains("NOT a bare continuation object"),
                "key={bad_key}, got: {err}"
            );
        }

        // 2. Malformed continuation (`{"wait_for": ...}`) emits expected shapes + skeleton.
        let mut bad_cont = valid_base();
        bad_cont["continuation"] = json!({"wait_for": ["peer_message"]});
        let cont_err = parse_decision(&serde_json::to_vec(&bad_cont).expect("serialize"))
            .expect_err("malformed continuation must be rejected")
            .to_string();
        assert!(cont_err.contains("Invalid decision at continuation"), "got: {cont_err}");
        assert!(cont_err.contains("wait_for"), "got: {cont_err}");
        assert!(
            cont_err.contains(DECISION_V5_SKELETON),
            "malformed continuation must include DECISION_V5_SKELETON, got: {cont_err}"
        );

        // 3. Malformed maintenance (`[]`) emits expected shapes + skeleton.
        let mut bad_maint = valid_base();
        bad_maint["maintenance"] = json!([]);
        let maint_err = parse_decision(&serde_json::to_vec(&bad_maint).expect("serialize"))
            .expect_err("malformed maintenance must be rejected")
            .to_string();
        assert!(maint_err.contains("Invalid decision at maintenance"), "got: {maint_err}");
        assert!(maint_err.contains("no_change"), "got: {maint_err}");
        assert!(
            maint_err.contains(DECISION_V5_SKELETON),
            "malformed maintenance must include DECISION_V5_SKELETON, got: {maint_err}"
        );

        // 4. Static wait continuation schema accepts `peer_paused` in on_events regex.
        let wait_schema = static_wait_continuation_schema(true);
        let pattern = wait_schema["properties"]["on_events"]["items"]["pattern"]
            .as_str()
            .expect("on_events pattern");
        assert!(
            pattern.contains("|peer_paused|"),
            "wait continuation schema pattern must include peer_paused, got: {pattern}"
        );
    }

    #[test]
    fn birth_beat2_schema_allows_bounded_repair_and_active_schema_aligns_character_tools() {
        let beat2 = local_llm_decision_schema(&LocalLlmSchemaContext {
            active: false,
            accepted: false,
            has_birth_candidate: true,
            context_recovery: false,
        });
        assert_eq!(beat2["properties"]["operations"]["minItems"], json!(0));
        assert_eq!(beat2["properties"]["operations"]["maxItems"], json!(1));
        assert_eq!(
            beat2["properties"]["operations"]["items"]["$ref"],
            json!("#/$defs/InitOperation")
        );
        let nm_branches = beat2["properties"]["next_model"]["oneOf"]
            .as_array()
            .expect("Beat 2 next_model.oneOf");
        assert!(
            nm_branches
                .iter()
                .any(|b| b["properties"]["kind"]["const"] == "activate"),
            "Beat 2 must allow activate"
        );
        assert!(
            nm_branches
                .iter()
                .any(|b| b["properties"]["kind"]["const"] == "preserve"),
            "Beat 2 must allow preserve when repairing via persona.initialize"
        );

        let active_local = local_llm_decision_schema(&LocalLlmSchemaContext {
            active: true,
            accepted: true,
            has_birth_candidate: false,
            context_recovery: false,
        });
        let op_branches = active_local["$defs"]["Operation"]["oneOf"]
            .as_array()
            .expect("active Operation.oneOf");
        for tool in ["persona.patch", "persona.assess"] {
            assert!(
                op_branches
                    .iter()
                    .any(|b| b["properties"]["tool"]["const"] == tool),
                "expected {tool} typed branch in ACTIVE_HOT_TYPED_TOOLS"
            );
        }
        let activate_branch = active_local["$defs"]["NextModel"]["oneOf"]
            .as_array()
            .expect("NextModel.oneOf")
            .iter()
            .find(|b| b["properties"]["kind"]["const"] == "activate")
            .expect("activate branch");
        assert_eq!(
            activate_branch["properties"]["expected_model"]["$ref"],
            json!("#/$defs/ObjectOrSha256")
        );

        // Both LocalLlm and prompt `decision_schema(true)` align on canonical array `Appraisal.features`
        // with maxItems=18 and nullable `value`.
        for (label, schema) in [
            ("local_llm", &active_local),
            ("decision_schema", &decision_schema(true).expect("decision_schema(true)")),
        ] {
            let feats = &schema["$defs"]["Appraisal"]["properties"]["features"];
            assert_eq!(feats["type"], json!("array"), "{label}: features type");
            assert_eq!(feats["maxItems"], json!(18), "{label}: maxItems=18");
            let val_any_of = feats["items"]["properties"]["value"]["anyOf"]
                .as_array()
                .unwrap_or_else(|| panic!("{label}: nullable value anyOf"));
            assert!(
                val_any_of.iter().any(|v| v["type"] == "null"),
                "{label}: value must allow null"
            );
            assert!(
                val_any_of.iter().any(|v| v["type"] == "number"),
                "{label}: value must allow number"
            );
        }

        // `parse_decision` next_model error hints document `current_development` and `follow_up`.
        let bad_nm = serde_json::to_vec(&json!({
            "version": 5,
            "invocation": "call-nm",
            "work": {"status": "ongoing", "reason": "r", "evidence": [], "remaining": []},
            "operations": [],
            "maintenance": {"kind": "no_change"},
            "next_model": {"kind": "bogus"},
            "next_context": {"appraisal": {"kind": "keep"}, "references": [], "tools": [], "working_note": ""},
            "continuation": {"kind": "ready", "purpose": "p"},
            "reply": null
        }))
        .expect("serialize");
        let nm_err = parse_decision(&bad_nm).expect_err("bad next_model").to_string();
        assert!(nm_err.contains("current_development"), "got: {nm_err}");
        assert!(nm_err.contains("follow_up"), "got: {nm_err}");
    }
}
