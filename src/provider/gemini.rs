//! Native Google Gemini / AI Studio Direct Provider Wire (`gemini_generate_content_v1`).
//!
//! Uses `x-goog-api-key` header (zero URL query-key leakage), streams
//! `POST /v1beta/models/{model}:streamGenerateContent?alt=sse`, maps native
//! `thought: true` content parts directly into `LivePreviewSnapshot::reasoning`,
//! and sanitizes `$defs`/`$ref` in `DecisionV5` `responseJsonSchema` with automatic
//! fallback to a forced `submit_decision` function declaration for preview models.

use super::{
    chat_completions, digest, error_classify, identifier, json_object_schema,
    model_matches_requested, output_items, public_reply, repetition, reply_progress, sse,
    sse_frame, AccessMode, AttemptReceipt, Cancellation, Failure, ImageInput, InputHistory,
    ReportedTerminalStatus, RetainedOutputItems, RetainedResponseId, StreamDiagnostic, Usage,
    WireProfile,
};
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

/// Build the streaming generateContent endpoint URL using an optional loopback base override.
pub fn stream_generate_content_url_with_base(
    base_override: Option<&str>,
    model_id: &str,
) -> String {
    let clean = model_id
        .trim()
        .strip_prefix("models/")
        .unwrap_or(model_id.trim());
    match base_override.map(str::trim).filter(|s| !s.is_empty()) {
        None => stream_generate_content_url(clean),
        Some(base) => {
            let trimmed = base.trim_end_matches('/');
            if trimmed.ends_with("/v1beta/models") {
                format!("{trimmed}/{clean}:streamGenerateContent?alt=sse")
            } else if trimmed.ends_with("/v1beta") {
                format!("{trimmed}/models/{clean}:streamGenerateContent?alt=sse")
            } else {
                format!("{trimmed}/v1beta/models/{clean}:streamGenerateContent?alt=sse")
            }
        }
    }
}

/// Build the paginated models catalogue URL (`GET /v1beta/models`).
pub fn models_list_url(page_token: Option<&str>) -> String {
    match page_token.map(str::trim).filter(|t| !t.is_empty()) {
        Some(tok) => {
            let encoded: String = url::form_urlencoded::byte_serialize(tok.as_bytes()).collect();
            format!("{GEMINI_API_BASE}/models?pageSize=100&pageToken={encoded}")
        }
        None => format!("{GEMINI_API_BASE}/models?pageSize=100"),
    }
}

/// Inline `$defs`/`$ref` and strip keywords unsupported by Gemini's `responseJsonSchema`.
pub fn sanitize_gemini_schema(schema: &Value) -> Value {
    let mut defs: BTreeMap<String, Value> = BTreeMap::new();
    for key in ["$defs", "definitions"] {
        if let Some(map) = schema.get(key).and_then(Value::as_object) {
            for (k, v) in map {
                defs.insert(k.clone(), v.clone());
            }
        }
    }
    sanitize_node(schema, &defs, 0)
}

fn sanitize_node(node: &Value, defs: &BTreeMap<String, Value>, depth: usize) -> Value {
    if depth > 24 {
        return json!({"type": "object"});
    }
    match node {
        Value::Object(map) => {
            if let Some(ref_str) = map.get("$ref").and_then(Value::as_str) {
                if let Some(name) = ref_str
                    .strip_prefix("#/$defs/")
                    .or_else(|| ref_str.strip_prefix("#/definitions/"))
                {
                    if let Some(target) = defs.get(name) {
                        return sanitize_node(target, defs, depth + 1);
                    }
                }
            }
            if let Some(ref_str) = map
                .get("allOf")
                .and_then(Value::as_array)
                .filter(|arr| arr.len() == 1)
                .and_then(|arr| arr[0].as_object())
                .filter(|obj| {
                    obj.keys()
                        .all(|k| matches!(k.as_str(), "$ref" | "description" | "title" | "$comment"))
                })
                .and_then(|obj| obj.get("$ref"))
                .and_then(Value::as_str)
            {
                if let Some(name) = ref_str
                    .strip_prefix("#/$defs/")
                    .or_else(|| ref_str.strip_prefix("#/definitions/"))
                {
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
                        | "definitions"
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
    if decision_schema != &json_object_schema() {
        gen_cfg.insert(
            "responseJsonSchema".into(),
            sanitize_gemini_schema(decision_schema),
        );
    }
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

fn thinking_config_for_effort(effort: &str) -> Option<Value> {
    match effort.trim().to_ascii_lowercase().as_str() {
        "none" => Some(json!({ "thinkingBudget": 0 })),
        "minimal" => Some(json!({ "includeThoughts": true, "thinkingBudget": 512 })),
        "low" => Some(json!({ "includeThoughts": true, "thinkingBudget": 1024 })),
        "medium" => Some(json!({ "includeThoughts": true, "thinkingBudget": 4096 })),
        "high" => Some(json!({ "includeThoughts": true, "thinkingBudget": 8192 })),
        "xhigh" | "max" => Some(json!({ "includeThoughts": true, "thinkingBudget": 16384 })),
        _ => None,
    }
}

/// Build the full Gemini `generateContent` request body for `DirectProvider`,
/// supporting `systemInstruction` from `reusable_prefix_bytes`, multi-turn `contents`
/// from `InputHistory`, base64 `images` via `inlineData`, `generationConfig`
/// (`responseMimeType` + optional `responseJsonSchema`), `maxOutputTokens`, and
/// optional `thinkingConfig`.
#[allow(clippy::too_many_arguments)]
pub(super) fn body(
    profile: &WireProfile,
    model: &str,
    effort: &str,
    prompt: &str,
    reusable_prefix_bytes: Option<usize>,
    images: &[ImageInput],
    input_history: Option<&InputHistory>,
    schema: &Value,
    max_output_tokens: Option<u64>,
) -> Result<Value, Failure> {
    if max_output_tokens == Some(0) {
        return Err(Failure::Configuration);
    }
    if reusable_prefix_bytes
        .is_some_and(|n| n == 0 || n >= prompt.len() || !prompt.is_char_boundary(n))
    {
        return Err(Failure::Configuration);
    }

    let (system_parts, changing_text) = if let Some(boundary) = reusable_prefix_bytes {
        let (prefix, changing) = prompt.split_at(boundary);
        (
            vec![
                json!({ "text": profile.instructions }),
                json!({ "text": prefix }),
            ],
            changing,
        )
    } else {
        (vec![json!({ "text": profile.instructions })], prompt)
    };

    let mut contents: Vec<Value> = input_history
        .map(|h| h.items(model, profile))
        .transpose()?
        .unwrap_or_default();

    let mut user_parts = Vec::with_capacity(1 + images.len());
    user_parts.push(json!({ "text": changing_text }));
    for image in images {
        let (mime_type, data) = image
            .image_url
            .strip_prefix("data:")
            .and_then(|url| url.split_once(";base64,"))
            .ok_or(Failure::Configuration)?;
        user_parts.push(json!({
            "inlineData": {
                "mimeType": mime_type,
                "data": data,
            }
        }));
    }

    // Merge consecutive trailing user turns cleanly to respect Gemini role alternation.
    if let Some(last) = contents
        .last_mut()
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("user"))
    {
        if let Some(existing_parts) = last.get_mut("parts").and_then(Value::as_array_mut) {
            existing_parts.append(&mut user_parts);
        } else {
            last["parts"] = Value::Array(user_parts);
        }
    } else {
        contents.push(json!({
            "role": "user",
            "parts": user_parts,
        }));
    }

    let mut gen_cfg = Map::new();
    gen_cfg.insert("responseMimeType".into(), json!("application/json"));
    if schema != &json_object_schema() {
        gen_cfg.insert("responseJsonSchema".into(), sanitize_gemini_schema(schema));
    }
    if let Some(max_tok) = max_output_tokens {
        gen_cfg.insert("maxOutputTokens".into(), json!(max_tok));
    }
    if let Some(thinking_cfg) = thinking_config_for_effort(effort) {
        gen_cfg.insert("thinkingConfig".into(), thinking_cfg);
    }

    Ok(json!({
        "systemInstruction": {
            "parts": system_parts
        },
        "contents": contents,
        "generationConfig": Value::Object(gen_cfg)
    }))
}

pub(super) fn retained_decision_matches(items: &Value, expected: &[u8]) -> Option<bool> {
    let Some(output) = items["terminal_output"].as_array() else {
        return Some(false);
    };
    if items["format"] != output_items::GEMINI_FORMAT
        || !items["completed_item_events"]
            .as_object()
            .is_some_and(serde_json::Map::is_empty)
        || output.len() != 1
        || output[0]["role"] != "model"
    {
        return Some(false);
    }
    let Some(parts) = output[0]["parts"].as_array() else {
        return Some(false);
    };
    let mut text_parts = parts
        .iter()
        .filter(|part| !part["thought"].as_bool().unwrap_or(false));
    let Some(decision_part) = text_parts.next() else {
        return Some(false);
    };
    if text_parts.next().is_some()
        || decision_part["text"].as_str().map(str::as_bytes) != Some(expected)
    {
        return Some(false);
    }
    if let Some(hash) = items.get("decision_input_sha256") {
        if *hash != digest(expected) {
            return Some(false);
        }
    }
    Some(true)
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
    pub cached_content_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub finish_reason: Option<String>,
    pub model_version: Option<String>,
    pub response_id: Option<String>,
    pub prompt_block_reason: Option<String>,
}

/// Parse a single Gemini `streamGenerateContent?alt=sse` JSON payload, separating
/// `thought: true` reasoning parts from output text and `submit_decision` tool calls.
pub fn parse_sse_chunk(payload: &Value) -> GeminiSseDelta {
    let mut delta = GeminiSseDelta::default();
    if let Some(model_ver) = payload
        .get("modelVersion")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        delta.model_version = Some(model_ver.to_owned());
    }
    if let Some(resp_id) = payload
        .get("responseId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        delta.response_id = Some(resp_id.to_owned());
    }
    if let Some(block_reason) = payload
        .pointer("/promptFeedback/blockReason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        delta.prompt_block_reason = Some(block_reason.to_owned());
    }
    if let Some(cand) = payload
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
    {
        if let Some(reason) = cand
            .get("finishReason")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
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
        delta.cached_content_tokens = usage
            .get("cachedContentTokenCount")
            .and_then(Value::as_u64);
        delta.total_tokens = usage.get("totalTokenCount").and_then(Value::as_u64);
    }
    delta
}

fn classify_gemini_error(err: &Value) -> error_classify::RemoteErrorLabels {
    let status = err.get("status").and_then(Value::as_str);
    let msg = err.get("message").and_then(Value::as_str);
    let mut labels = error_classify::classify_remote_error(
        err.get("type").or_else(|| err.get("status")),
        err.get("code"),
        msg,
    );
    match status {
        Some("INVALID_ARGUMENT" | "FAILED_PRECONDITION")
            if !matches!(
                labels.error_type,
                Some("insufficient_quota" | "billing_error")
            ) =>
        {
            labels.error_type = Some("invalid_request_error");
            labels.error_type_sha256 = None;
        }
        Some("UNAUTHENTICATED") => {
            labels.error_type = Some("authentication_error");
            labels.error_type_sha256 = None;
        }
        Some("PERMISSION_DENIED") => {
            labels.error_type = Some("permission_error");
            labels.error_type_sha256 = None;
        }
        Some("NOT_FOUND") => {
            labels.error_type = Some("not_found_error");
            labels.error_type_sha256 = None;
        }
        Some("RESOURCE_EXHAUSTED") => {
            let hard_quota = labels.error_type == Some("insufficient_quota")
                || labels.error_code == Some("insufficient_quota")
                || msg.is_some_and(|m| {
                    error_classify::is_hard_quota_error_message(m, true)
                        || m.to_ascii_lowercase().contains("billing")
                });
            if hard_quota {
                labels.error_type = Some("insufficient_quota");
                labels.error_code = Some("insufficient_quota");
            } else {
                labels.error_type = Some("rate_limit_error");
                labels.error_code = Some("rate_limit_exceeded");
            }
            labels.error_type_sha256 = None;
            labels.error_code_sha256 = None;
        }
        Some("UNAVAILABLE" | "DEADLINE_EXCEEDED") => {
            labels.error_type = Some("service_unavailable_error");
            labels.error_type_sha256 = None;
        }
        Some("INTERNAL") => {
            labels.error_type = Some("server_error");
            labels.error_type_sha256 = None;
        }
        _ => {}
    }
    if let Some(code) = err.get("code").and_then(Value::as_u64) {
        if let Some((mapped_type, mapped_code)) = error_classify::classify_http_status(code) {
            if matches!(labels.error_type, None | Some("unrecognized")) {
                labels.error_type = Some(mapped_type);
                labels.error_type_sha256 = None;
            }
            if matches!(labels.error_code, None | Some("unrecognized")) {
                labels.error_code = mapped_code;
                labels.error_code_sha256 = None;
            }
        }
    }
    if msg.is_some_and(error_classify::is_context_length_overflow_message) {
        labels.error_type = Some("invalid_request_error");
        labels.error_code = Some("context_length_exceeded");
        labels.error_type_sha256 = None;
        labels.error_code_sha256 = None;
    }
    labels
}

fn is_content_filter_finish_reason(reason: &str) -> bool {
    matches!(
        reason,
        "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII" | "IMAGE_SAFETY"
    )
}

/// Streaming SSE collector for native Google Gemini `:streamGenerateContent?alt=sse`.
pub(super) struct GeminiStream {
    model: String,
    reported_model: Option<String>,
    response_id: Option<String>,
    frame: sse_frame::SseFrameParser,
    events: u64,
    substantive_events: u64,
    output: String,
    tool_args: Option<String>,
    reasoning: String,
    output_delta_events: u64,
    reasoning_delta_events: u64,
    last_rep_check_output_len: usize,
    last_rep_check_output_events: u64,
    last_rep_check_reasoning_len: usize,
    last_rep_check_reasoning_events: u64,
    json_tail_offset: Option<usize>,
    finish_reason: Option<String>,
    block_reason: Option<String>,
    raw_prompt_tokens: Option<u64>,
    raw_candidates_tokens: Option<u64>,
    raw_thoughts_tokens: Option<u64>,
    raw_cached_tokens: Option<u64>,
    raw_total_tokens: Option<u64>,
    diagnostic: Option<StreamDiagnostic>,
    remote_error_event: Option<Vec<u8>>,
    public_reply: Option<reply_progress::Projection>,
    cancellation: Cancellation,
    live_preview: public_reply::LivePreviewTracker,
}

impl GeminiStream {
    pub(super) fn new(
        model: &str,
        cancellation: &Cancellation,
        invocation: &str,
        effort: &str,
    ) -> Self {
        let public_reply = cancellation
            .reply
            .as_ref()
            .and_then(|reply| reply.bind(invocation, effort));
        Self {
            model: model.into(),
            reported_model: None,
            response_id: None,
            frame: sse_frame::SseFrameParser::new(),
            events: 0,
            substantive_events: 0,
            output: String::with_capacity(4096),
            tool_args: None,
            reasoning: String::new(),
            output_delta_events: 0,
            reasoning_delta_events: 0,
            last_rep_check_output_len: 0,
            last_rep_check_output_events: 0,
            last_rep_check_reasoning_len: 0,
            last_rep_check_reasoning_events: 0,
            json_tail_offset: None,
            finish_reason: None,
            block_reason: None,
            raw_prompt_tokens: None,
            raw_candidates_tokens: None,
            raw_thoughts_tokens: None,
            raw_cached_tokens: None,
            raw_total_tokens: None,
            diagnostic: None,
            remote_error_event: None,
            public_reply,
            cancellation: cancellation.clone(),
            live_preview: public_reply::LivePreviewTracker::new(),
        }
    }

    pub(super) fn error_event(&self) -> Option<&[u8]> {
        self.remote_error_event.as_deref()
    }

    pub(super) fn substantive_progress(&self) -> u64 {
        self.substantive_events
    }

    fn limit(&mut self, stage: &'static str, field: &'static str) -> Failure {
        self.public_reply = None;
        self.cancellation.clear_live_preview();
        self.diagnostic = Some(
            StreamDiagnostic::new(stage, Some(self.events.saturating_add(1)), "resource_limit")
                .with_field(field),
        );
        Failure::Limit
    }

    fn protocol(&mut self, stage: &'static str, rule: &'static str) -> Failure {
        self.public_reply = None;
        self.cancellation.clear_live_preview();
        self.diagnostic = Some(StreamDiagnostic::new(stage, Some(self.events), rule));
        Failure::Protocol
    }

    fn reported_model_mismatch(&mut self) -> Failure {
        self.public_reply = None;
        self.cancellation.clear_live_preview();
        self.diagnostic = Some(
            StreamDiagnostic::new("event", Some(self.events), "reported_model_mismatch")
                .with_field("modelVersion"),
        );
        Failure::ReportedModelMismatch
    }

    fn map_frame_error(&mut self, err: sse_frame::SseFrameError) -> Failure {
        match err {
            sse_frame::SseFrameError::StreamByteCountOverflow => Failure::Unrepresentable,
            sse_frame::SseFrameError::StreamLimitExceeded => {
                self.limit("sse_frame", "stream_bytes")
            }
            sse_frame::SseFrameError::FrameLimitExceeded => {
                self.limit("sse_frame", "frame_bytes")
            }
            sse_frame::SseFrameError::InvalidUtf8 => {
                self.protocol("sse_frame", "frame_invalid_utf8")
            }
            sse_frame::SseFrameError::UnsupportedField => {
                self.protocol("sse_frame", "invalid_sse_line")
            }
            sse_frame::SseFrameError::EventWithoutData => {
                self.protocol("sse_frame", "frame_event_without_data")
            }
        }
    }

    fn observe_reported_model(&mut self, reported: &str) -> Result<(), Failure> {
        if !identifier(reported) {
            return Err(self.reported_model_mismatch());
        }
        if self
            .reported_model
            .as_deref()
            .is_some_and(|prev| prev != reported)
        {
            return Err(self.reported_model_mismatch());
        }
        if self.reported_model.is_none() {
            self.reported_model = Some(reported.to_owned());
        }
        if !model_matches_requested(AccessMode::GeminiApiKey, &self.model, reported) {
            return Err(self.reported_model_mismatch());
        }
        Ok(())
    }

    fn record_finish_reason(&mut self, reason: &str) {
        match self.finish_reason.as_deref() {
            Some(prev) if prev != "STOP" => {}
            _ => {
                self.finish_reason = Some(reason.to_owned());
            }
        }
    }

    fn observe_public_reply_tail(&mut self) {
        let off = if let Some(off) = self.json_tail_offset {
            Some(off)
        } else if let Some(json_tail) = chat_completions::streaming_carrier_json_tail(&self.output)
        {
            let off = self.output.len() - json_tail.len();
            self.json_tail_offset = Some(off);
            Some(off)
        } else {
            None
        };
        if let (Some(pub_reply), Some(off)) = (&mut self.public_reply, off) {
            if let Some(tail) = self.output.get(off..) {
                pub_reply.observe_item_buffered(0, tail, false);
            }
        }
    }

    fn flush_final_reasoning_preview(&mut self) {
        if !self.reasoning.is_empty() {
            self.live_preview
                .capture_reasoning_tail(&self.cancellation, &self.reasoning);
        }
    }

    fn update_live_preview(&mut self) {
        let has_active_reply = self
            .public_reply
            .as_ref()
            .is_some_and(reply_progress::Projection::has_active_reply);
        if has_active_reply {
            self.flush_final_reasoning_preview();
            self.live_preview.note_reply_streaming(&self.cancellation);
            return;
        }
        if let Some(off) = self.json_tail_offset {
            self.flush_final_reasoning_preview();
            if let Some(tail) = self.output.get(off..) {
                self.live_preview.observe_json(&self.cancellation, tail);
            }
        } else if self.tool_args.as_deref().is_some_and(|s| !s.is_empty()) {
            self.flush_final_reasoning_preview();
            if let Some(args) = self.tool_args.as_deref() {
                self.live_preview.observe_json(&self.cancellation, args);
            }
        } else if !self.reasoning.is_empty() {
            self.live_preview
                .observe_reasoning(&self.cancellation, &self.reasoning);
        }
    }

    pub(super) fn push(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        self.frame
            .observe_chunk(bytes.len())
            .map_err(|err| self.map_frame_error(err))?;
        let mut remaining = bytes;
        loop {
            while let Some(direct_frame) = self
                .frame
                .try_next_direct_frame(&mut remaining)
                .map_err(|err| self.map_frame_error(err))?
            {
                self.consume_frame_data(direct_frame.data)?;
            }
            if remaining.is_empty() {
                break;
            }
            match self
                .frame
                .next_event(&mut remaining)
                .map_err(|err| self.map_frame_error(err))?
            {
                Some(event) => {
                    self.consume_frame_data(&event.data)?;
                }
                None => break,
            }
        }
        if let Some(pub_reply) = &mut self.public_reply {
            pub_reply.flush();
        }
        self.update_live_preview();
        Ok(())
    }

    fn consume_frame_data(&mut self, raw_data: &str) -> Result<(), Failure> {
        let trimmed = raw_data.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        self.events = self.events.checked_add(1).ok_or(Failure::Unrepresentable)?;
        let v: Value = crate::files::parse_json_unique(trimmed.as_bytes()).map_err(|err| {
            self.protocol(
                "event",
                match err {
                    crate::files::JsonProfileError::InvalidJson => "invalid_json_chunk",
                    crate::files::JsonProfileError::DuplicateKey => "event_json_duplicate_key",
                },
            )
        })?;
        // Gemini streaming endpoints can emit array-wrapped errors `[{"error": {...}}]`.
        let root = if let Some(arr) = v.as_array() {
            if arr.len() == 1
                && arr[0].is_object()
                && arr[0].get("error").is_some_and(|e| !e.is_null())
            {
                &arr[0]
            } else {
                return Err(self.protocol("event", "invalid_json_chunk"));
            }
        } else if v.is_object() {
            &v
        } else {
            return Err(self.protocol("event", "invalid_json_chunk"));
        };
        if let Some(err) = root.get("error").filter(|e| !e.is_null()) {
            self.public_reply = None;
            self.cancellation.clear_live_preview();
            self.remote_error_event = Some(raw_data.as_bytes().to_vec());
            let classified = classify_gemini_error(err);
            self.diagnostic = Some(
                StreamDiagnostic::new("event", Some(self.events), "provider_error")
                    .with_event_type(Some("error"))
                    .with_remote_error(classified),
            );
            return Err(Failure::RemoteFailure);
        }
        if let Some(model_val) = root.get("modelVersion").filter(|m| !m.is_null()) {
            match model_val.as_str() {
                Some("") => {}
                Some(m) => self.observe_reported_model(m)?,
                None => return Err(self.reported_model_mismatch()),
            }
        }

        let mut made_progress = false;

        if self.response_id.is_none() {
            if let Some(id) = root
                .get("responseId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                self.response_id = Some(id.to_owned());
            }
        }
        if let Some(block_reason) = root
            .pointer("/promptFeedback/blockReason")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            self.block_reason = Some(block_reason.to_owned());
            made_progress = true;
        }

        let mut saw_reasoning = false;
        let mut saw_output = false;
        let mut tool_args_json: Option<String> = None;
        if let Some(cand) = root
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
        {
            if let Some(parts) = cand.pointer("/content/parts").and_then(Value::as_array) {
                for part in parts {
                    let is_thought = part.get("thought").and_then(Value::as_bool).unwrap_or(false);
                    if let Some(text) = part
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        if is_thought {
                            if self
                                .reasoning
                                .len()
                                .checked_add(text.len())
                                .is_none_or(|len| len > sse::MAX_CARRIER_TEXT_BYTES)
                            {
                                return Err(self.limit("event", "reasoning_text_bytes"));
                            }
                            self.reasoning.push_str(text);
                            saw_reasoning = true;
                        } else {
                            if self
                                .output
                                .len()
                                .checked_add(text.len())
                                .is_none_or(|len| len > sse::MAX_CARRIER_TEXT_BYTES)
                            {
                                return Err(self.limit("event", "carrier_text_bytes"));
                            }
                            self.output.push_str(text);
                            saw_output = true;
                        }
                    }
                    if let Some(s) = part
                        .get("functionCall")
                        .filter(|fc| {
                            fc.get("name").and_then(Value::as_str) == Some("submit_decision")
                        })
                        .and_then(|fc| fc.get("args"))
                        .and_then(|args| serde_json::to_string(args).ok())
                    {
                        tool_args_json = Some(s);
                    }
                }
            }
            if let Some(reason) = cand
                .get("finishReason")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                self.record_finish_reason(reason);
                made_progress = true;
            }
        }

        if saw_reasoning {
            self.reasoning_delta_events = self.reasoning_delta_events.saturating_add(1);
            if repetition::maybe_detect_runaway_repetition(
                &self.reasoning,
                self.reasoning_delta_events,
                &mut self.last_rep_check_reasoning_len,
                &mut self.last_rep_check_reasoning_events,
            ) {
                return Err(self.limit("event", "runaway_repetition"));
            }
            made_progress = true;
        }
        if saw_output {
            self.output_delta_events = self.output_delta_events.saturating_add(1);
            if repetition::maybe_detect_runaway_repetition(
                &self.output,
                self.output_delta_events,
                &mut self.last_rep_check_output_len,
                &mut self.last_rep_check_output_events,
            ) {
                return Err(self.limit("event", "runaway_repetition"));
            }
            self.observe_public_reply_tail();
            made_progress = true;
        }
        if let Some(args) = tool_args_json {
            if args.len() > sse::MAX_CARRIER_TEXT_BYTES {
                return Err(self.limit("event", "carrier_text_bytes"));
            }
            if self.output.is_empty() {
                if let Some(pub_reply) = &mut self.public_reply {
                    // Use distinct item index 1 (output text uses 0) and unbind before
                    // replacing `tool_args` so non-monotonic snapshots never corrupt or panic.
                    pub_reply.unbind_item_buffered();
                    pub_reply.observe_item_buffered(1, &args, false);
                }
            }
            self.tool_args = Some(args);
            made_progress = true;
        }
        if let Some(usage) = root.get("usageMetadata") {
            if let Some(n) = usage.get("promptTokenCount").and_then(Value::as_u64) {
                self.raw_prompt_tokens = Some(n);
                made_progress = true;
            }
            if let Some(n) = usage.get("candidatesTokenCount").and_then(Value::as_u64) {
                self.raw_candidates_tokens = Some(n);
                made_progress = true;
            }
            if let Some(n) = usage.get("thoughtsTokenCount").and_then(Value::as_u64) {
                self.raw_thoughts_tokens = Some(n);
                made_progress = true;
            }
            if let Some(n) = usage
                .get("cachedContentTokenCount")
                .and_then(Value::as_u64)
            {
                self.raw_cached_tokens = Some(self.raw_cached_tokens.map_or(n, |prev| prev.max(n)));
                made_progress = true;
            }
            if let Some(n) = usage.get("totalTokenCount").and_then(Value::as_u64) {
                self.raw_total_tokens = Some(n);
                made_progress = true;
            }
        }

        if made_progress {
            self.substantive_events = self.substantive_events.saturating_add(1);
        }
        Ok(())
    }

    fn normalized_usage(&self) -> (Usage, bool) {
        let mut usage = Usage {
            input_tokens: self.raw_prompt_tokens,
            cached_input_tokens: self.raw_cached_tokens,
            reasoning_tokens: self.raw_thoughts_tokens,
            ..Usage::default()
        };
        let mut cached_exceeded_input = false;
        if let (Some(cached), Some(input)) = (usage.cached_input_tokens, usage.input_tokens) {
            if cached > input {
                usage.cached_input_tokens = None;
                cached_exceeded_input = true;
            }
        }
        usage.output_tokens = match (self.raw_candidates_tokens, self.raw_thoughts_tokens) {
            (Some(candidates), Some(thoughts)) => {
                // Gemini 2.5 reports `candidatesTokenCount` disjoint from `thoughtsTokenCount`
                // (`totalTokenCount == promptTokenCount + candidatesTokenCount + thoughtsTokenCount`).
                // Normalize `output_tokens` to include thoughts when disjoint so canonical
                // accounting invariants (`reasoning_tokens <= output_tokens`, `input + output == total`) hold.
                let already_included = self
                    .raw_prompt_tokens
                    .zip(self.raw_total_tokens)
                    .is_some_and(|(p, tot)| p.saturating_add(candidates) == tot);
                if already_included {
                    Some(candidates)
                } else {
                    candidates.checked_add(thoughts)
                }
            }
            (Some(candidates), None) => Some(candidates),
            (None, Some(thoughts)) => Some(thoughts),
            (None, None) => None,
        };
        usage.total_tokens = self.raw_total_tokens.or_else(|| {
            usage
                .input_tokens
                .zip(usage.output_tokens)
                .and_then(|(input, output)| input.checked_add(output))
        });
        (usage, cached_exceeded_input)
    }

    pub(super) fn finish(&mut self) -> Result<String, Failure> {
        if let Some(event) = self
            .frame
            .finish()
            .map_err(|err| self.map_frame_error(err))?
        {
            self.consume_frame_data(&event.data)?;
        }

        if self.finish_reason.is_none() && self.block_reason.is_some() {
            self.public_reply = None;
            self.cancellation.clear_live_preview();
            self.diagnostic = Some(
                StreamDiagnostic::new("stream_eof", Some(self.events), "prompt_blocked")
                    .with_field("blockReason")
                    .with_incomplete_reason("content_filter"),
            );
            return Err(Failure::RemoteFailure);
        }

        match self.finish_reason.as_deref() {
            Some("STOP") => {}
            None => {
                return Err(self.protocol("stream_eof", "eof_unfinished_or_uncompleted"));
            }
            Some("MAX_TOKENS") => {
                self.public_reply = None;
                self.cancellation.clear_live_preview();
                self.diagnostic = Some(
                    StreamDiagnostic::new("stream_eof", Some(self.events), "finish_reason_length")
                        .with_field("finishReason")
                        .with_incomplete_reason("max_output_tokens"),
                );
                return Err(Failure::RemoteFailure);
            }
            Some(reason) if is_content_filter_finish_reason(reason) => {
                self.public_reply = None;
                self.cancellation.clear_live_preview();
                self.diagnostic = Some(
                    StreamDiagnostic::new(
                        "stream_eof",
                        Some(self.events),
                        "finish_reason_content_filter",
                    )
                    .with_field("finishReason")
                    .with_incomplete_reason("content_filter"),
                );
                return Err(Failure::RemoteFailure);
            }
            Some(_) => {
                self.public_reply = None;
                self.cancellation.clear_live_preview();
                self.diagnostic = Some(
                    StreamDiagnostic::new(
                        "stream_eof",
                        Some(self.events),
                        "finish_reason_unsupported",
                    )
                    .with_field("finishReason"),
                );
                return Err(Failure::RemoteFailure);
            }
        }

        let raw = if self.output.trim().is_empty() {
            self.tool_args.as_deref().unwrap_or("")
        } else {
            self.output.as_str()
        };
        let normalized = chat_completions::normalize_carrier_json(raw);
        if normalized.is_empty() {
            return Err(self.protocol("stream_eof", "empty_gemini_response"));
        }
        self.flush_final_reasoning_preview();
        if let Some(pub_reply) = &mut self.public_reply {
            pub_reply.terminal(&normalized);
        }
        self.output = normalized.clone();
        Ok(normalized)
    }

    pub(super) fn receipt(&self, r: &mut AttemptReceipt, failed: bool) {
        r.stream_bytes_observed = self.frame.observed_bytes() as u64;
        r.event_count = self.events;
        let completed = !failed
            && !self.output.is_empty()
            && self.finish_reason.as_deref() == Some("STOP");
        r.response_completed = completed;
        r.reported_terminal_status = match self.finish_reason.as_deref() {
            Some("STOP") => Some(ReportedTerminalStatus::Completed),
            Some("MAX_TOKENS") => Some(ReportedTerminalStatus::Incomplete),
            Some(reason) if is_content_filter_finish_reason(reason) => {
                Some(ReportedTerminalStatus::Incomplete)
            }
            Some(_) => Some(ReportedTerminalStatus::Failed),
            None if self.block_reason.is_some() => Some(ReportedTerminalStatus::Incomplete),
            None => None,
        };
        r.stream_diagnostic = self.diagnostic.clone();
        r.response_id = self
            .response_id
            .as_deref()
            .and_then(RetainedResponseId::from_wire);
        r.response_id_sha256 = self.response_id.as_ref().map(|id| digest(id.as_bytes()));
        r.reported_model = self.reported_model.clone();
        let (usage, cached_exceeded_input) = self.normalized_usage();
        r.usage = usage;
        let safe_finish_reason = self.finish_reason.as_deref().map(|reason| match reason {
            "STOP" => "STOP",
            "MAX_TOKENS" => "MAX_TOKENS",
            "SAFETY" => "SAFETY",
            "RECITATION" => "RECITATION",
            "BLOCKLIST" => "BLOCKLIST",
            "PROHIBITED_CONTENT" => "PROHIBITED_CONTENT",
            "SPII" => "SPII",
            "IMAGE_SAFETY" => "IMAGE_SAFETY",
            _ => "unrecognized",
        });
        let mut progress = json!({
            "profile": "provider-stream-progress-v1",
            "wire": "gemini",
            "response_completed": completed,
            "finish_reason": safe_finish_reason,
            "content_bytes": self.output.len(),
            "reasoning_bytes": self.reasoning.len(),
        });
        if cached_exceeded_input {
            progress["usage_note"] = json!("cached_tokens_exceeded_input_dropped");
        }
        r.stream_progress = Some(progress);
        if completed {
            r.private_output_items = Some(RetainedOutputItems::capture_gemini(
                &self.output,
                (!self.reasoning.is_empty()).then_some(self.reasoning.as_str()),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resource_exhausted_distinguishes_hard_quota_from_transient_rate_limit() {
        for msg in [
            "You exceeded your current quota, please check your plan.",
            "Quota exceeded for metric: generate_content_free_tier_requests, limit: 0",
            "Please enable billing on your Google Cloud project.",
        ] {
            let labels = classify_gemini_error(&json!({
                "code": 429,
                "status": "RESOURCE_EXHAUSTED",
                "message": msg
            }));
            assert_eq!(labels.error_type, Some("insufficient_quota"), "msg={msg}");
            assert_eq!(labels.error_code, Some("insufficient_quota"), "msg={msg}");
        }

        for transient_msg in [
            "Resource has been exhausted (requests per minute).",
            "Quota exceeded for metric: rpm, limit: 05",
            "Quota exceeded for metric: rpm, limit: 0.5",
        ] {
            let transient = classify_gemini_error(&json!({
                "code": 429,
                "status": "RESOURCE_EXHAUSTED",
                "message": transient_msg
            }));
            assert_eq!(
                transient.error_type,
                Some("rate_limit_error"),
                "msg={transient_msg}"
            );
            assert_eq!(
                transient.error_code,
                Some("rate_limit_exceeded"),
                "msg={transient_msg}"
            );
        }

        let validation = classify_gemini_error(&json!({
            "code": 400,
            "status": "INVALID_ARGUMENT",
            "message": "limit: 0 is invalid"
        }));
        assert_eq!(validation.error_type, Some("invalid_request_error"));
        assert_eq!(validation.error_code, None);
    }

    #[test]
    fn gemini_context_length_overflow_and_billing_guard() {
        let overflow = classify_gemini_error(&json!({
            "code": 400,
            "status": "INVALID_ARGUMENT",
            "message": "The input token count (1500000) exceeds the maximum number of tokens allowed (1048576)."
        }));
        assert_eq!(overflow.error_type, Some("invalid_request_error"));
        assert_eq!(overflow.error_code, Some("context_length_exceeded"));

        // FAILED_PRECONDITION with billing_error must not overwrite billing_error.
        let billing = classify_gemini_error(&json!({
            "code": 400,
            "status": "FAILED_PRECONDITION",
            "type": "billing_error",
            "message": "Billing account disabled."
        }));
        assert_eq!(billing.error_type, Some("billing_error"));
        assert_eq!(billing.error_code, Some("insufficient_quota"));
    }

    #[test]
    fn gemini_models_list_url_percent_encodes_page_token() {
        assert_eq!(
            models_list_url(None),
            format!("{GEMINI_API_BASE}/models?pageSize=100")
        );
        let url = models_list_url(Some("tok+with/base64==&injected=1"));
        assert_eq!(
            url,
            format!("{GEMINI_API_BASE}/models?pageSize=100&pageToken=tok%2Bwith%2Fbase64%3D%3D%26injected%3D1")
        );
    }

    #[test]
    fn gemini_stream_parses_array_wrapped_sse_error_and_handles_mixed_function_call_utf8() {
        // Array-wrapped SSE error `[{"error": {...}}]` classifies as RemoteFailure with context_length_exceeded.
        let cancel = Cancellation::with_public_reply("inv-err");
        let mut stream = GeminiStream::new("gemini-2.5-flash", &cancel, "inv-err", "default");
        let sse_err = format!(
            "data: {}\n\n",
            json!([{
                "error": {
                    "code": 400,
                    "status": "INVALID_ARGUMENT",
                    "message": "The input token count (1200000) exceeds the maximum number of tokens allowed (1048576)."
                }
            }])
        );
        assert_eq!(stream.push(sse_err.as_bytes()), Err(Failure::RemoteFailure));
        let diag = stream.diagnostic.as_ref().expect("diagnostic populated");
        assert_eq!(diag.remote_error_type, Some("invalid_request_error"));
        assert_eq!(diag.remote_error_code, Some("context_length_exceeded"));
        assert!(stream.error_event().is_some());

        // Mixed functionCall followed by multi-byte UTF-8 text DecisionV5 must never panic
        // and must stream live public_reply cleanly across distinct item indices.
        let cancel2 = Cancellation::with_public_reply("inv-v5-mix");
        let mut stream2 = GeminiStream::new("gemini-2.5-flash", &cancel2, "inv-v5-mix", "low");
        let fc_chunk = format!(
            "data: {}\n\n",
            json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [{
                            "functionCall": {
                                "name": "submit_decision",
                                "args": {"version": 5, "invocation": "inv-v5-mix", "reply": "abcde"}
                            }
                        }]
                    }
                }],
                "modelVersion": "gemini-2.5-flash"
            })
        );
        stream2.push(fc_chunk.as_bytes()).unwrap();
        let text_chunk = format!(
            "data: {}\n\n",
            json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [{
                            "text": r#"{"version":5,"invocation":"inv-v5-mix","reply":"🚀 世界"}"#
                        }]
                    },
                    "finishReason": "STOP"
                }],
                "modelVersion": "gemini-2.5-flash"
            })
        );
        stream2.push(text_chunk.as_bytes()).unwrap();
        let (_, reply) = cancel2.public_reply_since(0).expect("live v5 reply");
        assert_eq!(reply, Some(("🚀 世界".to_owned(), false)));
        let final_out = stream2.finish().unwrap();
        assert!(final_out.contains("🚀 世界"));
    }
}
