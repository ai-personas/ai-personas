//! Native Messages wire handling. Provider events remain native evidence;
//! they are never rewritten as fictitious Responses events.
use super::*;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

pub(super) const TOOL: &str = "submit_decision";

const MAX_CACHE_BREAKPOINTS: usize = 4;
const INITIAL_ACCUMULATOR_CAPACITY: usize = 4096;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FastContentBlockDelta<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    index: u64,
    #[serde(borrow)]
    delta: FastInputJsonDelta<'a>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FastInputJsonDelta<'a> {
    #[serde(rename = "type", borrow)]
    kind: Cow<'a, str>,
    #[serde(borrow)]
    partial_json: Cow<'a, str>,
}

fn validate_boundary(prompt: &str, boundary: Option<usize>) -> Result<(), Failure> {
    if boundary.is_some_and(|n| n == 0 || n >= prompt.len() || !prompt.is_char_boundary(n)) {
        return Err(Failure::Configuration);
    }
    Ok(())
}

fn is_cacheable_block(block: &Value) -> bool {
    let Some(obj) = block.as_object() else {
        return false;
    };
    match obj.get("type").and_then(Value::as_str) {
        Some("thinking" | "redacted_thinking") => false,
        Some("text") => obj
            .get("text")
            .and_then(Value::as_str)
            .is_some_and(|t| !t.is_empty()),
        Some("tool_use" | "tool_result" | "image" | "document") => true,
        _ => false,
    }
}

fn push_or_merge_message(messages: &mut Vec<Value>, msg: Value) {
    if msg.get("role").and_then(Value::as_str) == Some("user") {
        if let Some(last) = messages
            .last_mut()
            .filter(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        {
            let mut new_blocks = match msg.get("content") {
                Some(Value::Array(arr)) => arr.clone(),
                Some(Value::String(s)) if !s.is_empty() => {
                    vec![json!({"type": "text", "text": s})]
                }
                _ => Vec::new(),
            };
            match last.get_mut("content") {
                Some(Value::Array(existing)) => {
                    existing.append(&mut new_blocks);
                    return;
                }
                Some(Value::String(existing_text)) => {
                    let mut combined = Vec::new();
                    if !existing_text.is_empty() {
                        combined.push(json!({"type": "text", "text": existing_text.clone()}));
                    }
                    combined.append(&mut new_blocks);
                    last["content"] = Value::Array(combined);
                    return;
                }
                _ => {}
            }
        }
    }
    messages.push(msg);
}

fn image_blocks(images: &[ImageInput]) -> Result<Vec<Value>, Failure> {
    let mut blocks = Vec::with_capacity(images.len());
    for image in images {
        let (media_type, data) = image
            .image_url
            .strip_prefix("data:")
            .and_then(|url| url.split_once(";base64,"))
            .ok_or(Failure::Configuration)?;
        blocks.push(json!({"type":"image", "source":{"type":"base64","media_type":media_type,"data":data}}));
    }
    Ok(blocks)
}

pub(super) fn current(
    prompt: &str,
    boundary: Option<usize>,
    stable_user_prefix_bytes: Option<usize>,
    images: &[ImageInput],
) -> Result<Value, Failure> {
    validate_boundary(prompt, boundary)?;
    let prefix_offset = boundary.unwrap_or(0);
    let changing = &prompt[prefix_offset..];
    let mut content = Vec::with_capacity(2 + images.len());
    let mut split_applied = false;
    if let Some(split) = stable_user_prefix_bytes {
        if split > prefix_offset && split < prompt.len() && prompt.is_char_boundary(split) {
            let rel = split - prefix_offset;
            let (stable_part, volatile_part) = changing.split_at(rel);
            if !stable_part.is_empty() && !volatile_part.is_empty() {
                content.push(json!({"type": "text", "text": stable_part}));
                content.push(json!({"type": "text", "text": volatile_part}));
                split_applied = true;
            }
        }
    }
    if !split_applied {
        content.push(json!({"type": "text", "text": changing}));
    }
    content.extend(image_blocks(images)?);
    Ok(json!({"role": "user", "content": content}))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn body(profile: &WireProfile, model: &str, effort: &str, prompt: &str,
    boundary: Option<usize>, stable_user_prefix_bytes: Option<usize>, images: &[ImageInput],
    history: Option<&InputHistory>, schema: &Value, max_output_tokens: Option<u64>) -> Result<Value, Failure> {
    let max = max_output_tokens.filter(|n| *n > 0).ok_or(Failure::Configuration)?;
    validate_boundary(prompt, boundary)?;
    let mut breakpoints: usize = 0;
    let system = if let Some(n) = boundary {
        breakpoints += 1;
        json!([
            {"type": "text", "text": profile.instructions},
            {"type": "text", "text": &prompt[..n], "cache_control": {"type": "ephemeral"}},
        ])
    } else {
        json!([
            {"type": "text", "text": profile.instructions},
        ])
    };
    let raw_history = history.map(|h| h.items(model, profile)).transpose()?.unwrap_or_default();
    let mut messages: Vec<Value> = Vec::with_capacity(raw_history.len() + 1);
    for msg in raw_history {
        push_or_merge_message(&mut messages, msg);
    }
    // Count any existing cache_control blocks in history so we strictly stay <= 4 breakpoints.
    for msg in &messages {
        if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
            for block in blocks {
                if block.get("cache_control").is_some() {
                    breakpoints += 1;
                }
            }
        }
    }
    // Attach a cache breakpoint to the last cacheable history block (never thinking,
    // redacted_thinking, or empty text blocks).
    if breakpoints < MAX_CACHE_BREAKPOINTS {
        'history_bp: for msg in messages.iter_mut().rev() {
            if let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) {
                for block in blocks.iter_mut().rev() {
                    if is_cacheable_block(block) {
                        if let Some(obj) = block.as_object_mut() {
                            if !obj.contains_key("cache_control") {
                                obj.insert("cache_control".into(), json!({"type": "ephemeral"}));
                                breakpoints += 1;
                            }
                        }
                        break 'history_bp;
                    }
                }
            }
        }
    }
    let prefix_offset = boundary.unwrap_or(0);
    let changing = &prompt[prefix_offset..];
    let mut current_content = Vec::with_capacity(2 + images.len());
    let mut split_applied = false;
    if let Some(split) = stable_user_prefix_bytes {
        if split > prefix_offset && split < prompt.len() && prompt.is_char_boundary(split) {
            let rel = split - prefix_offset;
            let (stable_part, volatile_part) = changing.split_at(rel);
            if !stable_part.is_empty() && !volatile_part.is_empty() {
                if breakpoints < MAX_CACHE_BREAKPOINTS {
                    current_content.push(json!({
                        "type": "text",
                        "text": stable_part,
                        "cache_control": {"type": "ephemeral"},
                    }));
                    breakpoints += 1;
                } else {
                    current_content.push(json!({"type": "text", "text": stable_part}));
                }
                current_content.push(json!({"type": "text", "text": volatile_part}));
                split_applied = true;
            }
        }
    }
    if !split_applied {
        current_content.push(json!({"type": "text", "text": changing}));
    }
    current_content.extend(image_blocks(images)?);
    let _ = breakpoints;
    push_or_merge_message(&mut messages, json!({"role": "user", "content": current_content}));
    let mut body = json!({"model":model,"stream":true,"max_tokens":max,
        "system":system,"messages":messages,
        "tools":[{"name":TOOL,"description":"Return the complete decision JSON. This response carrier executes no operation.","input_schema":schema}],
        "tool_choice":{"type":"tool","name":TOOL,"disable_parallel_tool_use":true}});
    if effort != "default" { body["output_config"] = json!({"effort":effort}); }
    Ok(body)
}

/// Older receipts keep the parsed tool input but cannot establish its original byte encoding.
pub(super) fn retained_decision_matches(items: &Value, expected: &[u8]) -> Option<bool> {
    let Some(output) = items["terminal_output"].as_array() else { return Some(false) };
    let mut calls = output.iter().filter(|block| block["type"] == "tool_use");
    let Some(call) = calls.next() else { return Some(false) };
    if items["format"] != output_items::MESSAGES_FORMAT || calls.next().is_some()
        || !items["completed_item_events"].as_object().is_some_and(serde_json::Map::is_empty)
        || !output.iter().all(|block| matches!(block["type"].as_str(),
            Some("tool_use" | "text" | "thinking" | "redacted_thinking")))
        || call["name"] != TOOL || !call["id"].as_str().is_some_and(identifier)
        || !call["input"].is_object()
        || crate::files::parse_json_unique(expected).ok().as_ref() != Some(&call["input"])
    {
        return Some(false);
    }
    items.get("decision_input_sha256").map(|hash| *hash == digest(expected))
}

pub(super) enum Stream {
    Responses { collector: sse::Collector, model: String },
    Messages(Messages),
    ChatCompletions(chat_completions::ChatCompletions),
}
impl Stream {
    pub fn new(
        settings: &DirectSettings,
        carrier: bool,
        web_search: bool,
        cancellation: &Cancellation,
        invocation: &str,
    ) -> Self {
        if settings.mode == AccessMode::AnthropicApiKey {
            return Self::Messages(Messages::new(
                &settings.model,
                cancellation,
                invocation,
                &settings.effort,
            ));
        }
        if is_chat_completions_mode(settings.mode) {
            return Self::ChatCompletions(chat_completions::ChatCompletions::new(
                &settings.model,
                cancellation,
                invocation,
                &settings.effort,
            ));
        }
        let collector = sse::Collector::new(&settings.model)
            .with_mode(settings.mode)
            .with_decision_carrier(carrier)
            .with_web_search(web_search)
            .with_public_reply(cancellation, invocation, &settings.effort);
        Self::Responses { collector, model: settings.model.clone() }
    }
    pub fn push(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        match self {
            Self::Responses { collector, .. } => collector.push(bytes),
            Self::Messages(c) => c.push(bytes),
            Self::ChatCompletions(c) => c.push(bytes),
        }
    }
    pub fn finish(&mut self) -> Result<String, Failure> {
        match self {
            Self::Responses { collector, .. } => collector.finish(),
            Self::Messages(c) => c.finish(),
            Self::ChatCompletions(c) => c.finish(),
        }
    }
    pub fn error_event(&self) -> Option<&[u8]> {
        match self {
            Self::Responses { collector, .. } => collector.error_event(),
            Self::Messages(c) => c.remote_error_event.as_deref(),
            Self::ChatCompletions(c) => c.error_event(),
        }
    }
    pub fn substantive_progress(&self) -> u64 {
        match self {
            Self::Responses { collector, .. } => collector.substantive_progress(),
            Self::Messages(c) => c.substantive_events,
            Self::ChatCompletions(c) => c.substantive_progress(),
        }
    }
    pub fn receipt(&self, r: &mut AttemptReceipt, failed: bool) {
        match self {
            Self::Responses { collector:c, model } => {
                r.stream_bytes_observed = c.observed as u64;
                r.event_count = c.events as u64;
                r.response_completed = c.completed;
                r.reported_terminal_status = c.reported_terminal_status;
                r.stream_diagnostic = c.diagnostic.clone();
                r.response_id = c.retained_response_id();
                r.response_id_sha256 = c.response_id_sha256();
                r.private_output_items = c.retained_output_items.clone();
                r.web_search = c.web_search_receipt();
                r.reported_effort = c.reported_effort.clone();
                r.previous_reported_effort = c.previous_reported_effort.clone();
                r.reported_model = c.reported_model.clone().or_else(|| c.completed.then(|| model.clone()));
                r.usage = c.usage.clone();
                r.stream_progress = Some(c.progress_receipt());
            }
            Self::Messages(c) => {
                r.stream_bytes_observed = c.frame.observed_bytes() as u64;
                r.event_count = c.events;
                r.response_completed = c.stopped && c.stop_reason.as_deref() == Some("tool_use");
                r.reported_terminal_status = c.stop_reason.as_ref().map(|reason| if reason == "tool_use" {
                    ReportedTerminalStatus::Completed
                } else { ReportedTerminalStatus::Incomplete });
                r.stream_diagnostic = c.diagnostic.clone();
                r.response_id = c.id.as_deref().and_then(RetainedResponseId::from_wire);
                r.response_id_sha256 = c.id.as_ref().map(|id| digest(id.as_bytes()));
                r.reported_model = c.reported_model.clone();
                r.usage = c.usage.clone();
                r.stream_progress = failed.then(|| c.progress_receipt());
                if r.response_completed && c.closed.len() == c.blocks.len() {
                    let raw = c.raw_inputs.values().next().filter(|_| c.raw_inputs.len() == 1);
                    r.private_output_items = Some(RetainedOutputItems::capture_messages(
                        c.blocks.values().cloned().collect(), raw.map(String::as_str),
                    ));
                }
            }
            Self::ChatCompletions(c) => c.receipt(r, failed),
        }
    }
}

fn preallocated_buffer(initial: &str) -> String {
    let mut buf = String::with_capacity(initial.len().max(INITIAL_ACCUMULATOR_CAPACITY));
    buf.push_str(initial);
    buf
}

pub(super) struct Messages {
    model: String,
    reported_model: Option<String>,
    id: Option<String>,
    frame: sse_frame::SseFrameParser,
    events: u64,
    substantive_events: u64,
    blocks: BTreeMap<u64, Value>,
    tool_use_blocks: usize,
    partial: BTreeMap<u64, String>,
    partial_rep_check: BTreeMap<u64, usize>,
    text_buffers: BTreeMap<u64, String>,
    text_rep_check: BTreeMap<u64, usize>,
    thinking_buffers: BTreeMap<u64, String>,
    thinking_rep_check: BTreeMap<u64, usize>,
    signature_buffers: BTreeMap<u64, String>,
    total_text_bytes: usize,
    total_thinking_bytes: usize,
    total_signature_bytes: usize,
    raw_inputs: BTreeMap<u64, String>,
    closed: BTreeSet<u64>,
    stop_reason: Option<String>,
    stopped: bool,
    raw_input_tokens: Option<u64>,
    raw_output_tokens: Option<u64>,
    raw_cache_read_tokens: Option<u64>,
    raw_cache_write_tokens: Option<u64>,
    raw_cache_write_5m_tokens: Option<u64>,
    raw_cache_write_1h_tokens: Option<u64>,
    usage: Usage,
    diagnostic: Option<StreamDiagnostic>,
    remote_error_event: Option<Vec<u8>>,
    public_reply: Option<super::reply_progress::Projection>,
    cancellation: Cancellation,
    public_reply_rev: u64,
    public_reply_active: bool,
}
impl Messages {
    fn progress_receipt(&self) -> Value {
        let items: Vec<_> = self.blocks.iter().map(|(index, block)| {
            let kind = match block["type"].as_str() {
                Some("tool_use") => "decision",
                Some("text") => "message",
                Some("thinking" | "redacted_thinking") => "reasoning",
                _ => "unsupported",
            };
            let mut item = json!({"index":index,"kind":kind,"closed":self.closed.contains(index)});
            if kind == "decision" {
                item["partial_input_bytes"] = json!(self.partial.get(index).map(String::len));
                item["complete_input_bytes"] = json!(self.raw_inputs.get(index).map(String::len));
            } else if kind == "message" {
                let text_len = self
                    .text_buffers
                    .get(index)
                    .map(String::len)
                    .or_else(|| block["text"].as_str().map(str::len));
                item["text_bytes"] = json!(text_len);
            }
            item
        }).collect();
        json!({"profile":"provider-stream-progress-v1","wire":"messages","items":items,
            "buffered_line_bytes":self.frame.buffered_line_bytes(),
            "buffered_data_bytes":self.frame.buffered_data_bytes()})
    }

    fn new(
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
            id: None,
            frame: sse_frame::SseFrameParser::new(),
            events: 0,
            substantive_events: 0,
            blocks: BTreeMap::new(),
            tool_use_blocks: 0,
            partial: BTreeMap::new(),
            partial_rep_check: BTreeMap::new(),
            text_buffers: BTreeMap::new(),
            text_rep_check: BTreeMap::new(),
            thinking_buffers: BTreeMap::new(),
            thinking_rep_check: BTreeMap::new(),
            signature_buffers: BTreeMap::new(),
            total_text_bytes: 0,
            total_thinking_bytes: 0,
            total_signature_bytes: 0,
            raw_inputs: BTreeMap::new(),
            closed: BTreeSet::new(),
            stop_reason: None,
            stopped: false,
            raw_input_tokens: None,
            raw_output_tokens: None,
            raw_cache_read_tokens: None,
            raw_cache_write_tokens: None,
            raw_cache_write_5m_tokens: None,
            raw_cache_write_1h_tokens: None,
            usage: Usage::default(),
            diagnostic: None,
            remote_error_event: None,
            public_reply,
            cancellation: cancellation.clone(),
            public_reply_rev: 0,
            public_reply_active: false,
        }
    }
    fn sync_public_reply_state(&mut self) {
        if self.public_reply.is_none() {
            return;
        }
        if let Some((rev, reply)) = self.cancellation.public_reply_since(self.public_reply_rev) {
            self.public_reply_rev = rev;
            self.public_reply_active = reply.is_some();
            if self.public_reply_active {
                self.cancellation.clear_live_preview();
            }
        }
    }
    fn limit(&mut self, stage: &'static str, event_type: Option<&'static str>, field: &'static str) -> Failure {
        self.public_reply = None;
        self.public_reply_active = false;
        self.cancellation.clear_live_preview();
        let event_index = if stage == "sse_frame" {
            self.events.saturating_add(1)
        } else {
            self.events
        };
        self.diagnostic = Some(
            StreamDiagnostic::new(stage, Some(event_index), "resource_limit")
                .with_event_type(event_type)
                .with_field(field),
        );
        Failure::Limit
    }
    fn map_frame_error(&mut self, err: sse_frame::SseFrameError) -> Failure {
        match err {
            sse_frame::SseFrameError::StreamByteCountOverflow => Failure::Unrepresentable,
            sse_frame::SseFrameError::StreamLimitExceeded => {
                self.limit("sse_frame", None, "stream_bytes")
            }
            sse_frame::SseFrameError::FrameLimitExceeded => {
                self.limit("sse_frame", None, "frame_bytes")
            }
            sse_frame::SseFrameError::InvalidUtf8
            | sse_frame::SseFrameError::UnsupportedField
            | sse_frame::SseFrameError::EventWithoutData => Failure::Protocol,
        }
    }
    fn push(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        self.frame
            .observe_chunk(bytes.len())
            .map_err(|err| self.map_frame_error(err))?;
        let mut remaining = bytes;
        while !remaining.is_empty() {
            if let Some(data) = self
                .frame
                .try_next_direct_data(&mut remaining)
                .map_err(|err| self.map_frame_error(err))?
            {
                self.consume_frame_data(None, Cow::Borrowed(data))?;
                continue;
            }
            let Some(event) = self
                .frame
                .next_event(&mut remaining)
                .map_err(|err| self.map_frame_error(err))?
            else {
                break;
            };
            self.consume_frame_data(event.event.as_deref(), Cow::Owned(event.data))?;
        }
        Ok(())
    }
    fn consume_frame_data(
        &mut self,
        event_name: Option<&str>,
        data: Cow<'_, str>,
    ) -> Result<(), Failure> {
        if let Some(result) = self.try_consume_fast_input_json_delta(event_name, data.as_ref()) {
            return result;
        }
        let raw = data.into_owned().into_bytes();
        let value = crate::files::parse_json_unique(&raw).map_err(|_| Failure::Protocol)?;
        if event_name.is_some_and(|name| value["type"].as_str() != Some(name)) {
            return Err(Failure::Protocol);
        }
        self.consume(value, raw)
    }
    fn try_consume_fast_input_json_delta(
        &mut self,
        event_name: Option<&str>,
        data: &str,
    ) -> Option<Result<(), Failure>> {
        if event_name.is_some_and(|name| name != "content_block_delta")
            || !data.contains("\"input_json_delta\"")
        {
            return None;
        }
        let fast: FastContentBlockDelta<'_> = serde_json::from_str(data).ok()?;
        if fast.kind != "content_block_delta" || fast.delta.kind != "input_json_delta" {
            return None;
        }
        let outcome = (|| {
            self.events = self.events.checked_add(1).ok_or(Failure::Unrepresentable)?;
            if self.stopped {
                return Err(Failure::Protocol);
            }
            self.record_input_json_delta(fast.index, &fast.delta.partial_json)
        })();
        Some(outcome)
    }
    fn record_input_json_delta(&mut self, index: u64, piece: &str) -> Result<(), Failure> {
        if self.closed.contains(&index) {
            return Err(Failure::Protocol);
        }
        if self.blocks.get(&index).ok_or(Failure::Protocol)?["type"].as_str() != Some("tool_use") {
            return Err(Failure::Protocol);
        }
        let current_len = self.partial.get(&index).ok_or(Failure::Protocol)?.len();
        if current_len
            .checked_add(piece.len())
            .is_none_or(|len| len > sse::MAX_CARRIER_TEXT_BYTES)
        {
            return Err(self.limit("event", Some("content_block_delta"), "carrier_text_bytes"));
        }
        let runaway = {
            let buf = self.partial.get_mut(&index).ok_or(Failure::Protocol)?;
            buf.push_str(piece);
            let last_check = self.partial_rep_check.entry(index).or_insert(0);
            sse::check_runaway_repetition(buf, last_check)
        };
        if runaway {
            return Err(self.limit("event", Some("content_block_delta"), "runaway_repetition"));
        }
        if let Some(pub_reply) = &mut self.public_reply {
            if self.tool_use_blocks == 1 {
                if let Some(buf) = self.partial.get(&index) {
                    pub_reply.observe_item(index as usize, buf, false);
                }
            } else {
                pub_reply.unbind_item();
            }
        }
        self.sync_public_reply_state();
        if !self.public_reply_active && !piece.is_empty() {
            if let Some(buf) = self.partial.get(&index) {
                self.cancellation.record_live_preview(buf);
            }
        }
        if !piece.is_empty() {
            self.substantive_events = self.substantive_events.saturating_add(1);
        }
        Ok(())
    }
    fn observe_error(&mut self, v: &Value, raw: Vec<u8>) {
        self.remote_error_event = Some(raw);
        let error = v.get("error").filter(|error| error.is_object());
        let classified = error_classify::classify_remote_error(
            error.and_then(|e| e.get("type")),
            error.and_then(|e| e.get("code")),
            error.and_then(|e| e.get("message")).and_then(Value::as_str),
        );
        self.diagnostic = Some(
            StreamDiagnostic::new("event", Some(self.events), "provider_error")
                .with_event_type(Some("error"))
                .with_remote_error(classified),
        );
    }
    fn consume(&mut self, v: Value, raw: Vec<u8>) -> Result<(), Failure> {
        self.events = self.events.checked_add(1).ok_or(Failure::Unrepresentable)?;
        let kind = v["type"].as_str().ok_or(Failure::Protocol)?;
        if kind == "ping" { return Ok(()); }
        if self.stopped { return Err(Failure::Protocol); }
        match kind {
            "error" => {
                self.observe_error(&v, raw);
                return Err(Failure::RemoteFailure);
            }
            "message_start" => {
                if self.id.is_some() || v["message"]["role"] != "assistant" || v["message"]["type"] != "message"
                    || !v["message"]["content"].as_array().is_some_and(Vec::is_empty) { return Err(Failure::Protocol); }
                self.id = Some(v["message"]["id"].as_str().filter(|s| RetainedResponseId::from_wire(s).is_some()).ok_or(Failure::Protocol)?.into());
                let model = v["message"]["model"].as_str().filter(|s| identifier(s)).ok_or(Failure::Protocol)?;
                self.reported_model = Some(model.into());
                if !model_matches_requested(AccessMode::AnthropicApiKey, &self.model, model) {
                    return Err(Failure::ReportedModelMismatch);
                }
                self.observe_usage(&v["message"]["usage"])?;
                self.substantive_events = self.substantive_events.saturating_add(1);
            }
            "content_block_start" => {
                if self.id.is_none() || self.stop_reason.is_some() { return Err(Failure::Protocol); }
                let index = v["index"].as_u64().ok_or(Failure::Protocol)?;
                if index != self.blocks.len() as u64 || self.blocks.len() != self.closed.len() { return Err(Failure::Protocol); }
                let block = &v["content_block"];
                match block["type"].as_str() {
                    Some("tool_use") if block["name"] == TOOL && block["id"].as_str().is_some_and(identifier)
                        && block["input"].as_object().is_some_and(serde_json::Map::is_empty) => {
                        self.partial.insert(index, String::with_capacity(INITIAL_ACCUMULATOR_CAPACITY));
                        self.partial_rep_check.insert(index, 0);
                        self.tool_use_blocks += 1;
                    }
                    Some(kind @ ("text" | "thinking" | "redacted_thinking")) => {
                        if let Some(thinking) = block["thinking"].as_str() {
                            if thinking.len() > sse::MAX_CARRIER_TEXT_BYTES
                                || (kind == "thinking"
                                    && self
                                        .total_thinking_bytes
                                        .checked_add(thinking.len())
                                        .is_none_or(|len| len > sse::MAX_CARRIER_TEXT_BYTES))
                            {
                                return Err(self.limit(
                                    "event",
                                    Some("content_block_start"),
                                    "reasoning_text_bytes",
                                ));
                            }
                        }
                        if let Some(text) = block["text"].as_str() {
                            if text.len() > sse::MAX_CARRIER_TEXT_BYTES
                                || (kind == "text"
                                    && self
                                        .total_text_bytes
                                        .checked_add(text.len())
                                        .is_none_or(|len| len > sse::MAX_CARRIER_TEXT_BYTES))
                            {
                                return Err(self.limit(
                                    "event",
                                    Some("content_block_start"),
                                    "carrier_text_bytes",
                                ));
                            }
                        }
                        if let Some(sig) = block["signature"].as_str() {
                            if sig.len() > sse::MAX_CARRIER_TEXT_BYTES
                                || (kind == "thinking"
                                    && self
                                        .total_signature_bytes
                                        .checked_add(sig.len())
                                        .is_none_or(|len| len > sse::MAX_CARRIER_TEXT_BYTES))
                            {
                                return Err(self.limit(
                                    "event",
                                    Some("content_block_start"),
                                    "carrier_text_bytes",
                                ));
                            }
                        }
                        if kind == "text" {
                            let initial = block["text"].as_str().unwrap_or_default();
                            self.total_text_bytes += initial.len();
                            self.text_buffers.insert(index, preallocated_buffer(initial));
                            self.text_rep_check.insert(index, 0);
                            if !initial.is_empty() && !self.public_reply_active {
                                self.cancellation.record_live_preview(initial);
                            }
                        } else if kind == "thinking" {
                            let initial_thinking = block["thinking"].as_str().unwrap_or_default();
                            let initial_sig = block["signature"].as_str().unwrap_or_default();
                            self.total_thinking_bytes += initial_thinking.len();
                            self.total_signature_bytes += initial_sig.len();
                            self.thinking_buffers
                                .insert(index, preallocated_buffer(initial_thinking));
                            self.thinking_rep_check.insert(index, 0);
                            self.signature_buffers
                                .insert(index, preallocated_buffer(initial_sig));
                            if !initial_thinking.is_empty() && !self.public_reply_active {
                                self.cancellation.record_live_preview(initial_thinking);
                            }
                        }
                    }
                    _ => return Err(Failure::RemoteFailure),
                }
                self.blocks.insert(index, block.clone());
                self.substantive_events = self.substantive_events.saturating_add(1);
            }
            "content_block_delta" => {
                let index = v["index"].as_u64().ok_or(Failure::Protocol)?;
                if v["delta"]["type"].as_str() == Some("input_json_delta") {
                    let piece = v["delta"]["partial_json"].as_str().ok_or(Failure::Protocol)?;
                    return self.record_input_json_delta(index, piece);
                }
                if self.closed.contains(&index) { return Err(Failure::Protocol); }
                let (target, part) = match (
                    self.blocks.get(&index).ok_or(Failure::Protocol)?["type"].as_str(),
                    v["delta"]["type"].as_str(),
                ) {
                    (Some("text"), Some("text_delta")) => (1u8, "text"),
                    (Some("thinking"), Some("thinking_delta")) => (2u8, "thinking"),
                    (Some("thinking"), Some("signature_delta")) => (3u8, "signature"),
                    _ => return Err(Failure::Protocol),
                };
                let piece = v["delta"][part].as_str().ok_or(Failure::Protocol)?;
                match target {
                    1 => {
                        let current_len = self.text_buffers.get(&index).map_or(0, String::len);
                        let next_total = self.total_text_bytes.checked_add(piece.len());
                        if current_len
                            .checked_add(piece.len())
                            .is_none_or(|len| len > sse::MAX_CARRIER_TEXT_BYTES)
                            || next_total.is_none_or(|len| len > sse::MAX_CARRIER_TEXT_BYTES)
                        {
                            return Err(self.limit(
                                "event",
                                Some("content_block_delta"),
                                "carrier_text_bytes",
                            ));
                        }
                        self.total_text_bytes = next_total.unwrap();
                        let runaway = {
                            let buf = self
                                .text_buffers
                                .entry(index)
                                .or_insert_with(|| String::with_capacity(INITIAL_ACCUMULATOR_CAPACITY));
                            buf.push_str(piece);
                            let last_check = self.text_rep_check.entry(index).or_insert(0);
                            sse::check_runaway_repetition(buf, last_check)
                        };
                        if runaway {
                            return Err(self.limit(
                                "event",
                                Some("content_block_delta"),
                                "runaway_repetition",
                            ));
                        }
                        if !piece.is_empty() && !self.public_reply_active {
                            if let Some(buf) = self.text_buffers.get(&index) {
                                self.cancellation.record_live_preview(buf);
                            }
                        }
                    }
                    2 => {
                        let current_len = self.thinking_buffers.get(&index).map_or(0, String::len);
                        let next_total = self.total_thinking_bytes.checked_add(piece.len());
                        if current_len
                            .checked_add(piece.len())
                            .is_none_or(|len| len > sse::MAX_CARRIER_TEXT_BYTES)
                            || next_total.is_none_or(|len| len > sse::MAX_CARRIER_TEXT_BYTES)
                        {
                            return Err(self.limit(
                                "event",
                                Some("content_block_delta"),
                                "reasoning_text_bytes",
                            ));
                        }
                        self.total_thinking_bytes = next_total.unwrap();
                        let runaway = {
                            let buf = self
                                .thinking_buffers
                                .entry(index)
                                .or_insert_with(|| String::with_capacity(INITIAL_ACCUMULATOR_CAPACITY));
                            buf.push_str(piece);
                            let last_check = self.thinking_rep_check.entry(index).or_insert(0);
                            sse::check_runaway_repetition(buf, last_check)
                        };
                        if runaway {
                            return Err(self.limit(
                                "event",
                                Some("content_block_delta"),
                                "runaway_repetition",
                            ));
                        }
                        if !piece.is_empty() && !self.public_reply_active {
                            if let Some(buf) = self.thinking_buffers.get(&index) {
                                self.cancellation.record_live_preview(buf);
                            }
                        }
                    }
                    _ => {
                        let current_len = self.signature_buffers.get(&index).map_or(0, String::len);
                        let next_total = self.total_signature_bytes.checked_add(piece.len());
                        if current_len
                            .checked_add(piece.len())
                            .is_none_or(|len| len > sse::MAX_CARRIER_TEXT_BYTES)
                            || next_total.is_none_or(|len| len > sse::MAX_CARRIER_TEXT_BYTES)
                        {
                            return Err(self.limit(
                                "event",
                                Some("content_block_delta"),
                                "carrier_text_bytes",
                            ));
                        }
                        self.total_signature_bytes = next_total.unwrap();
                        self.signature_buffers
                            .entry(index)
                            .or_insert_with(|| String::with_capacity(INITIAL_ACCUMULATOR_CAPACITY))
                            .push_str(piece);
                    }
                }
                if !piece.is_empty() {
                    self.substantive_events = self.substantive_events.saturating_add(1);
                }
            }
            "content_block_stop" => {
                let index = v["index"].as_u64().ok_or(Failure::Protocol)?;
                let block = self.blocks.get_mut(&index).ok_or(Failure::Protocol)?;
                if !self.closed.insert(index) { return Err(Failure::Protocol); }
                self.partial_rep_check.remove(&index);
                self.text_rep_check.remove(&index);
                self.thinking_rep_check.remove(&index);
                if let Some(text) = self.text_buffers.remove(&index) {
                    block["text"] = Value::String(text);
                }
                if let Some(thinking) = self.thinking_buffers.remove(&index) {
                    block["thinking"] = Value::String(thinking);
                }
                if let Some(signature) = self.signature_buffers.remove(&index) {
                    if !signature.is_empty() || block.get("signature").is_some() {
                        block["signature"] = Value::String(signature);
                    }
                }
                if let Some(text) = self.partial.remove(&index) {
                    let effective = if text.is_empty()
                        && block["input"]
                            .as_object()
                            .is_some_and(serde_json::Map::is_empty)
                    {
                        "{}".to_owned()
                    } else {
                        text
                    };
                    block["input"] = crate::files::parse_json_unique(effective.as_bytes()).map_err(|_| Failure::Protocol)?;
                    if !block["input"].is_object() { return Err(Failure::Protocol); }
                    self.raw_inputs.insert(index, effective);
                }
                self.substantive_events = self.substantive_events.saturating_add(1);
            }
            "message_delta" => {
                if self.id.is_none() || self.blocks.len() != self.closed.len() { return Err(Failure::Protocol); }
                if let Some(reason_val) = v
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .filter(|val| !val.is_null())
                {
                    let reason = reason_val.as_str().ok_or(Failure::Protocol)?;
                    if self.stop_reason.is_none() {
                        self.stop_reason = Some(reason.into());
                    }
                }
                self.observe_usage(&v["usage"])?;
                self.substantive_events = self.substantive_events.saturating_add(1);
            }
            "message_stop" => {
                if self.stop_reason.is_none() || self.blocks.len() != self.closed.len() { return Err(Failure::Protocol); }
                self.stopped = true;
                self.substantive_events = self.substantive_events.saturating_add(1);
            }
            _ => return Err(Failure::Protocol),
        }
        Ok(())
    }
    fn observe_usage(&mut self, usage: &Value) -> Result<(), Failure> {
        if usage.is_null() {
            return Ok(());
        }
        if !usage.is_object() {
            return Err(Failure::Protocol);
        }
        for (name, slot) in [
            ("input_tokens", &mut self.raw_input_tokens),
            ("output_tokens", &mut self.raw_output_tokens),
            ("cache_read_input_tokens", &mut self.raw_cache_read_tokens),
            ("cache_creation_input_tokens", &mut self.raw_cache_write_tokens),
        ] {
            if let Some(value) = usage.get(name).filter(|v| !v.is_null()) {
                *slot = Some(value.as_u64().ok_or(Failure::Protocol)?);
            }
        }
        if let Some(creation) = usage.get("cache_creation").filter(|v| !v.is_null()) {
            if !creation.is_object() {
                return Err(Failure::Protocol);
            }
            for (name, slot) in [
                ("ephemeral_5m_input_tokens", &mut self.raw_cache_write_5m_tokens),
                ("ephemeral_1h_input_tokens", &mut self.raw_cache_write_1h_tokens),
            ] {
                if let Some(value) = creation.get(name).filter(|v| !v.is_null()) {
                    *slot = Some(value.as_u64().ok_or(Failure::Protocol)?);
                }
            }
        }
        let derived_cache_write = match (self.raw_cache_write_5m_tokens, self.raw_cache_write_1h_tokens) {
            (Some(a), Some(b)) => Some(a.checked_add(b).ok_or(Failure::Unrepresentable)?),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        let effective_cache_write = self.raw_cache_write_tokens.or(derived_cache_write);
        // Normalize Anthropic's disjoint input/cache counters into the canonical
        // provider invariant: input_tokens includes cached and cache-write tokens,
        // and total_tokens = input_tokens + output_tokens.
        self.usage.cached_input_tokens = self.raw_cache_read_tokens;
        self.usage.cache_write_input_tokens = effective_cache_write;
        self.usage.cache_write_5m_input_tokens = self.raw_cache_write_5m_tokens;
        self.usage.cache_write_1h_input_tokens = self.raw_cache_write_1h_tokens;
        self.usage.output_tokens = self.raw_output_tokens;
        self.usage.input_tokens = if self.raw_input_tokens.is_some()
            || self.raw_cache_read_tokens.is_some()
            || effective_cache_write.is_some()
        {
            let total_input = self
                .raw_input_tokens
                .unwrap_or(0)
                .checked_add(self.raw_cache_read_tokens.unwrap_or(0))
                .and_then(|sum| sum.checked_add(effective_cache_write.unwrap_or(0)))
                .ok_or(Failure::Unrepresentable)?;
            Some(total_input)
        } else {
            None
        };
        self.usage.total_tokens = match (self.usage.input_tokens, self.usage.output_tokens) {
            (Some(input), Some(output)) => {
                Some(input.checked_add(output).ok_or(Failure::Unrepresentable)?)
            }
            _ => None,
        };
        Ok(())
    }
    fn finish(&mut self) -> Result<String, Failure> {
        if self.frame.has_pending() || !self.stopped {
            self.diagnostic = Some(StreamDiagnostic::new(
                "stream_eof",
                None,
                "eof_unfinished_or_uncompleted",
            ));
            return Err(Failure::Protocol);
        }
        if self.stop_reason.as_deref() != Some("tool_use") { return Err(Failure::RemoteFailure); }
        let mut tools = self.blocks.iter().filter(|(_,v)| v["type"] == "tool_use");
        let (index, _) = tools.next().ok_or(Failure::Protocol)?;
        if tools.next().is_some() { return Err(Failure::Protocol); }
        let selected = self.raw_inputs.get(index).cloned().ok_or(Failure::Protocol)?;
        if let Some(pub_reply) = &mut self.public_reply {
            pub_reply.terminal(&selected);
        }
        Ok(selected)
    }
}
