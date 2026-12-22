//! Native Google Gemini / AI Studio Direct Provider Wire (`gemini_generate_content_v1`).
//!
//! Uses `x-goog-api-key` header (zero URL query-key leakage), streams
//! `POST /v1beta/models/{model}:streamGenerateContent?alt=sse`, maps native
//! `thought: true` content parts directly into `LivePreviewSnapshot::reasoning`,
//! and sanitizes `$defs`/`$ref` in `DecisionV5` `responseJsonSchema` with automatic
//! fallback to a forced `submit_decision` function declaration for preview models.

use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub const GEMINI_API_BASE: &str = "https://generativelanguage.googleapis.com/v1beta";

/// Build the streaming generateContent endpoint URL for `model_id` without embedding credentials in the query string.
pub fn stream_generate_content_url(model_id: &str) -> String {
    let clean = model_id
        .trim()
        .strip_prefix("models/")
        .unwrap_or(model_id.trim());
    format!("{GEMINI_API_BASE}/models/{clean}:streamGenerateContent?alt=sse")
}

/// Build the paginated models catalogue URL (`GET /v1beta/models`).
pub fn models_list_url(page_token: Option<&str>) -> String {
    match page_token.map(str::trim).filter(|t| !t.is_empty()) {
        Some(tok) => format!("{GEMINI_API_BASE}/models?pageSize=100&pageToken={tok}"),
        None => format!("{GEMINI_API_BASE}/models?pageSize=100"),
    }
}

/// Inline `$defs`/`$ref` and strip keywords unsupported by Gemini's `responseJsonSchema`.
pub fn sanitize_gemini_schema(schema: &Value) -> Value {
    let defs: BTreeMap<String, Value> = schema
        .get("$defs")
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();
    sanitize_node(schema, &defs, 0)
}

fn sanitize_node(node: &Value, defs: &BTreeMap<String, Value>, depth: usize) -> Value {
    if depth > 24 {
        return json!({"type": "object"});
    }
    match node {
        Value::Object(map) => {
            if let Some(ref_str) = map.get("$ref").and_then(Value::as_str) {
                if let Some(name) = ref_str.strip_prefix("#/$defs/") {
                    if let Some(target) = defs.get(name) {
                        return sanitize_node(target, defs, depth + 1);
                    }
                }
            }
            let mut out = Map::new();
            for (k, v) in map {
                if matches!(
                    k.as_str(),
                    "$schema"
                        | "$defs"
                        | "$id"
                        | "$comment"
                        | "title"
                        | "default"
                        | "examples"
                        | "additionalProperties"
                        | "const"
                ) {
                    if k == "const" {
                        out.insert("enum".into(), Value::Array(vec![v.clone()]));
                    }
                    continue;
                }
                if k == "properties" {
                    if let Some(props) = v.as_object() {
                        let mut clean_props = Map::new();
                        for (pk, pv) in props {
                            clean_props.insert(pk.clone(), sanitize_node(pv, defs, depth + 1));
                        }
                        out.insert(k.clone(), Value::Object(clean_props));
                    }
                } else if matches!(k.as_str(), "items" | "anyOf" | "oneOf" | "allOf") {
                    out.insert(k.clone(), sanitize_node(v, defs, depth + 1));
                } else {
                    out.insert(k.clone(), v.clone());
                }
            }
            Value::Object(out)
        }
        Value::Array(arr) => {
            Value::Array(arr.iter().map(|v| sanitize_node(v, defs, depth + 1)).collect())
        }
        other => other.clone(),
    }
}

/// Build a native Gemini `generateContent` request body using `responseJsonSchema`.
pub fn build_native_schema_request(
    system_instruction: &str,
    user_prompt: &str,
    decision_schema: &Value,
    max_output_tokens: Option<u64>,
    thinking_budget: Option<u32>,
) -> Value {
    let mut gen_cfg = Map::new();
    gen_cfg.insert("responseMimeType".into(), json!("application/json"));
    gen_cfg.insert(
        "responseJsonSchema".into(),
        sanitize_gemini_schema(decision_schema),
    );
    if let Some(max_tok) = max_output_tokens {
        gen_cfg.insert("maxOutputTokens".into(), json!(max_tok));
    }
    if let Some(budget) = thinking_budget {
        gen_cfg.insert(
            "thinkingConfig".into(),
            json!({
                "includeThoughts": true,
                "thinkingBudget": budget
            }),
        );
    }

    json!({
        "systemInstruction": {
            "parts": [{ "text": system_instruction }]
        },
        "contents": [{
            "role": "user",
            "parts": [{ "text": user_prompt }]
        }],
        "generationConfig": Value::Object(gen_cfg)
    })
}

/// Automatic fallback request body using a forced `submit_decision` function declaration
/// when a preview Gemini model rejects complex `responseJsonSchema`.
pub fn build_forced_tool_request(
    system_instruction: &str,
    user_prompt: &str,
    decision_schema: &Value,
    max_output_tokens: Option<u64>,
) -> Value {
    let mut gen_cfg = Map::new();
    if let Some(max_tok) = max_output_tokens {
        gen_cfg.insert("maxOutputTokens".into(), json!(max_tok));
    }
    json!({
        "systemInstruction": {
            "parts": [{ "text": system_instruction }]
        },
        "contents": [{
            "role": "user",
            "parts": [{ "text": user_prompt }]
        }],
        "tools": [{
            "functionDeclarations": [{
                "name": "submit_decision",
                "description": "Submit the complete DecisionV5 JSON envelope.",
                "parameters": sanitize_gemini_schema(decision_schema)
            }]
        }],
        "toolConfig": {
            "functionCallingConfig": {
                "mode": "ANY",
                "allowedFunctionNames": ["submit_decision"]
            }
        },
        "generationConfig": Value::Object(gen_cfg)
    })
}

/// Extracted delta from one Gemini SSE `data:` JSON chunk.
#[derive(Clone, Debug, Default)]
pub struct GeminiSseDelta {
    pub reasoning_delta: String,
    pub output_delta: String,
    pub tool_args_json: Option<String>,
    pub prompt_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub thoughts_tokens: Option<u64>,
    pub finish_reason: Option<String>,
}

/// Parse a single Gemini `streamGenerateContent?alt=sse` JSON payload, separating
/// `thought: true` reasoning parts from output text and `submit_decision` tool calls.
pub fn parse_sse_chunk(payload: &Value) -> GeminiSseDelta {
    let mut delta = GeminiSseDelta::default();
    if let Some(cand) = payload
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    {
        if let Some(reason) = cand.get("finishReason").and_then(Value::as_str) {
            delta.finish_reason = Some(reason.to_owned());
        }
        if let Some(parts) = cand.pointer("/content/parts").and_then(Value::as_array) {
            for part in parts {
                let is_thought = part.get("thought").and_then(Value::as_bool).unwrap_or(false);
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    if is_thought {
                        delta.reasoning_delta.push_str(text);
                    } else {
                        delta.output_delta.push_str(text);
                    }
                }
                if let Some(fc) = part.get("functionCall") {
                    if fc.get("name").and_then(Value::as_str) == Some("submit_decision") {
                        if let Some(args) = fc.get("args") {
                            if let Ok(s) = serde_json::to_string(args) {
                                delta.tool_args_json = Some(s);
                            }
                        }
                    }
                }
            }
        }
    }
    if let Some(usage) = payload.get("usageMetadata") {
        delta.prompt_tokens = usage.get("promptTokenCount").and_then(Value::as_u64);
        delta.output_tokens = usage.get("candidatesTokenCount").and_then(Value::as_u64);
        delta.thoughts_tokens = usage.get("thoughtsTokenCount").and_then(Value::as_u64);
    }
    delta
}
