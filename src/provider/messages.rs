//! Native Messages wire handling. Provider events remain native evidence;
//! they are never rewritten as fictitious Responses events.
use super::*;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

const TOOL: &str = "submit_decision";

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

fn chunk_contains_top_level_key(chunk: &str, start: &str, comma: &str, brace: &str) -> bool {
    chunk.starts_with(start) || chunk.contains(comma) || chunk.contains(brace)
}

fn find_pre_shared_commission_chunk(chunks: &[&str], prefix_chunk_count: usize) -> Option<usize> {
    if prefix_chunk_count == 0 {
        return None;
    }
    let sc_idx = chunks
        .iter()
        .position(|c| {
            chunk_contains_top_level_key(
                c,
                "\"shared_commission\":",
                ",\"shared_commission\":",
                "{\"shared_commission\":",
            )
        })
        .or_else(|| {
            chunks.iter().position(|c| {
                chunk_contains_top_level_key(
                    c,
                    "\"tray_2_commission\":",
                    ",\"tray_2_commission\":",
                    "{\"tray_2_commission\":",
                )
            })
        });
    if let Some(k) = sc_idx {
        if k > 0 {
            return Some((k - 1).min(prefix_chunk_count - 1));
        }
    }
    None
}

fn pick_best_midpoint_chunk(
    chunks: &[&str],
    lo_inclusive: usize,
    hi_exclusive: usize,
    excluded: &BTreeSet<usize>,
) -> Option<usize> {
    if lo_inclusive >= hi_exclusive {
        return None;
    }
    let total_bytes: usize = chunks[lo_inclusive..hi_exclusive]
        .iter()
        .map(|c| c.len())
        .sum();
    let target = total_bytes / 2;
    let mut cumulative: usize = 0;
    let mut best: Option<(usize, usize, usize)> = None;
    for (offset, chunk) in chunks[lo_inclusive..hi_exclusive].iter().enumerate() {
        let idx = lo_inclusive + offset;
        cumulative = cumulative.saturating_add(chunk.len());
        if excluded.contains(&idx) {
            continue;
        }
        let dist = cumulative.abs_diff(target);
        let candidate = (dist, usize::MAX - chunk.len(), idx);
        if best.is_none_or(|b| candidate < b) {
            best = Some(candidate);
        }
    }
    best.map(|(_, _, idx)| idx)
}

fn select_cache_breakpoint_indices(
    chunks: &[&str],
    prefix_chunk_count: usize,
    remaining: usize,
) -> BTreeSet<usize> {
    let mut cached_indices = BTreeSet::new();
    if remaining == 0 || prefix_chunk_count == 0 {
        return cached_indices;
    }
    if remaining >= prefix_chunk_count {
        cached_indices.extend(0..prefix_chunk_count);
        return cached_indices;
    }
    let tray_3_end = find_pre_shared_commission_chunk(chunks, prefix_chunk_count);
    let last_stable = prefix_chunk_count - 1;
    if remaining == 1 {
        cached_indices.insert(tray_3_end.unwrap_or(last_stable));
        return cached_indices;
    }
    // Always keep chunk 0 (`core_tool_cards` / cross-persona work-static header),
    // then prioritize the `tray_3_chosen_pages` end checkpoint (immediately before
    // volatile `shared_commission`), plus the final stable chunk when budget permits.
    cached_indices.insert(0);
    if let Some(t3) = tray_3_end {
        cached_indices.insert(t3);
    }
    if cached_indices.len() < remaining {
        cached_indices.insert(last_stable);
    }
    let pre_sc_hi = tray_3_end.unwrap_or(last_stable);
    while cached_indices.len() < remaining {
        if let Some(idx) = pick_best_midpoint_chunk(chunks, 1, pre_sc_hi, &cached_indices)
            .or_else(|| pick_best_midpoint_chunk(chunks, 1, last_stable, &cached_indices))
            .or_else(|| {
                (0..prefix_chunk_count)
                    .rev()
                    .find(|i| !cached_indices.contains(i))
            })
        {
            cached_indices.insert(idx);
        } else {
            break;
        }
    }
    cached_indices
}

#[allow(clippy::too_many_arguments)]
pub(super) fn body(profile: &WireProfile, model: &str, effort: &str, prompt: &str,
    boundary: Option<usize>, stable_user_prefix_bytes: Option<usize>,
    user_checkpoint_boundaries: &[usize], images: &[ImageInput],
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
    // Strip stale `cache_control` annotations from historical messages so multi-turn
    // histories never accumulate >4 total cache breakpoints across system + history + current.
    for msg in &mut messages {
        if let Some(blocks) = msg.get_mut("content").and_then(Value::as_array_mut) {
            for block in blocks {
                if let Some(obj) = block.as_object_mut() {
                    obj.remove("cache_control");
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
                            obj.insert("cache_control".into(), json!({"type": "ephemeral"}));
                            breakpoints += 1;
                        }
                        break 'history_bp;
                    }
                }
            }
        }
    }
    let prefix_offset = boundary.unwrap_or(0);
    let changing = &prompt[prefix_offset..];
    let boundaries = normalized_user_boundaries(
        prompt,
        prefix_offset,
        stable_user_prefix_bytes,
        user_checkpoint_boundaries,
    );
    let mut current_content = Vec::with_capacity(boundaries.len() + 1 + images.len());
    if boundaries.is_empty() {
        current_content.push(json!({"type": "text", "text": changing}));
    } else {
        let mut chunks: Vec<&str> = Vec::with_capacity(boundaries.len() + 1);
        let mut cursor = prefix_offset;
        for &b in &boundaries {
            let chunk = &prompt[cursor..b];
            if !chunk.is_empty() {
                chunks.push(chunk);
            }
            cursor = b;
        }
        let tail = &prompt[cursor..];
        if !tail.is_empty() {
            chunks.push(tail);
        }
        if chunks.len() <= 1 {
            current_content.push(json!({"type": "text", "text": changing}));
        } else {
            let prefix_chunk_count = chunks.len() - 1;
            let remaining = MAX_CACHE_BREAKPOINTS.saturating_sub(breakpoints);
            let cached_indices =
                select_cache_breakpoint_indices(&chunks, prefix_chunk_count, remaining);
            for (idx, chunk) in chunks.iter().enumerate() {
                if cached_indices.contains(&idx) && breakpoints < MAX_CACHE_BREAKPOINTS {
                    current_content.push(json!({
                        "type": "text",
                        "text": chunk,
                        "cache_control": {"type": "ephemeral"},
                    }));
                    breakpoints += 1;
                } else {
                    current_content.push(json!({"type": "text", "text": chunk}));
                }
            }
        }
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
    Some(
        items
            .get("decision_input_sha256")
            .is_some_and(|hash| *hash == digest(expected)),
    )
}

pub(super) enum Stream {
    Responses { collector: Box<sse::Collector> },
    Messages(Box<Messages>),
    ChatCompletions(Box<chat_completions::ChatCompletions>),
    Gemini(Box<gemini::GeminiStream>),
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
            return Self::Messages(Box::new(Messages::new(
                &settings.model,
                cancellation,
                invocation,
                &settings.effort,
            )));
        }
        if settings.mode == AccessMode::GeminiApiKey {
            return Self::Gemini(Box::new(gemini::GeminiStream::new(
                &settings.model,
                cancellation,
                invocation,
                &settings.effort,
            )));
        }
        if is_chat_completions_mode(settings.mode) {
            return Self::ChatCompletions(Box::new(chat_completions::ChatCompletions::new(
                &settings.model,
                cancellation,
                invocation,
                &settings.effort,
            )));
        }
        let collector = sse::Collector::new(&settings.model)
            .with_mode(settings.mode)
            .with_decision_carrier(carrier)
            .with_web_search(web_search)
            .with_public_reply(cancellation, invocation, &settings.effort);
        Self::Responses {
            collector: Box::new(collector),
        }
    }
    pub fn push(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        match self {
            Self::Responses { collector, .. } => collector.push(bytes),
            Self::Messages(c) => c.push(bytes),
            Self::ChatCompletions(c) => c.push(bytes),
            Self::Gemini(c) => c.push(bytes),
        }
    }
    pub fn finish(&mut self) -> Result<String, Failure> {
        match self {
            Self::Responses { collector, .. } => collector.finish(),
            Self::Messages(c) => c.finish(),
            Self::ChatCompletions(c) => c.finish(),
            Self::Gemini(c) => c.finish(),
        }
    }
    pub fn error_event(&self) -> Option<&[u8]> {
        match self {
            Self::Responses { collector, .. } => collector.error_event(),
            Self::Messages(c) => c.remote_error_event.as_deref(),
            Self::ChatCompletions(c) => c.error_event(),
            Self::Gemini(c) => c.error_event(),
        }
    }
    pub fn substantive_progress(&self) -> u64 {
        match self {
            Self::Responses { collector, .. } => collector.substantive_progress(),
            Self::Messages(c) => c.substantive_events,
            Self::ChatCompletions(c) => c.substantive_progress(),
            Self::Gemini(c) => c.substantive_progress(),
        }
    }
    pub fn receipt(&self, r: &mut AttemptReceipt, failed: bool) {
        match self {
            Self::Responses { collector: c } => {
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
                r.reported_model = c.reported_model.clone();
                r.usage = c.usage.clone();
                r.stream_progress = Some(c.progress_receipt());
            }
            Self::Messages(c) => {
                r.stream_bytes_observed = c.frame.observed_bytes() as u64;
                r.event_count = c.events;
                r.response_completed = c.stopped && c.stop_reason.as_deref() == Some("tool_use");
                r.reported_terminal_status = c.stop_reason.as_deref().map(|reason| match reason {
                    "tool_use" => ReportedTerminalStatus::Completed,
                    "max_tokens" | "model_context_window_exceeded" | "refusal" | "pause_turn" => {
                        ReportedTerminalStatus::Incomplete
                    }
                    _ => ReportedTerminalStatus::Failed,
                });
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
            Self::Gemini(c) => c.receipt(r, failed),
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
    total_redacted_thinking_bytes: usize,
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
    live_preview: super::public_reply::LivePreviewTracker,
    last_json_preview_block: Option<u64>,
    last_text_preview_block: Option<u64>,
    last_thinking_preview_block: Option<u64>,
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
            total_redacted_thinking_bytes: 0,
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
            live_preview: super::public_reply::LivePreviewTracker::new(),
            last_json_preview_block: None,
            last_text_preview_block: None,
            last_thinking_preview_block: None,
        }
    }
    fn flush_final_reasoning_preview(&mut self) {
        if let Some(idx) = self.last_thinking_preview_block {
            if let Some(buf) = self.thinking_buffers.get(&idx).filter(|s| !s.is_empty()) {
                self.live_preview
                    .capture_reasoning_tail(&self.cancellation, buf);
                return;
            }
        }
        if let Some(idx) = self.last_text_preview_block {
            if let Some(buf) = self.text_buffers.get(&idx).filter(|s| !s.is_empty()) {
                self.live_preview
                    .capture_reasoning_tail(&self.cancellation, buf);
            }
        }
    }

    fn update_live_preview(&mut self) {
        let has_active_reply = self
            .public_reply
            .as_ref()
            .is_some_and(super::reply_progress::Projection::has_active_reply);
        if has_active_reply {
            self.flush_final_reasoning_preview();
            self.live_preview.note_reply_streaming(&self.cancellation);
            return;
        }
        if let Some(idx) = self.last_json_preview_block {
            if self.partial.get(&idx).is_some_and(|s| !s.is_empty()) {
                self.flush_final_reasoning_preview();
                if let Some(buf) = self.partial.get(&idx) {
                    self.live_preview.observe_json(&self.cancellation, buf);
                }
                return;
            }
        }
        if let Some(idx) = self.last_thinking_preview_block {
            if let Some(buf) = self.thinking_buffers.get(&idx).filter(|s| !s.is_empty()) {
                self.live_preview.observe_reasoning(&self.cancellation, buf);
                return;
            }
        }
        if let Some(idx) = self.last_text_preview_block {
            if let Some(buf) = self.text_buffers.get(&idx).filter(|s| !s.is_empty()) {
                self.live_preview.observe_reasoning(&self.cancellation, buf);
            }
        }
    }
    fn limit(&mut self, stage: &'static str, event_type: Option<&'static str>, field: &'static str) -> Failure {
        self.public_reply = None;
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
    fn protocol(&mut self, stage: &'static str, rule: &'static str) -> Failure {
        self.public_reply = None;
        self.cancellation.clear_live_preview();
        self.diagnostic = Some(StreamDiagnostic::new(stage, Some(self.events), rule));
        Failure::Protocol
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
    fn push(&mut self, bytes: &[u8]) -> Result<(), Failure> {
        self.frame
            .observe_chunk(bytes.len())
            .map_err(|err| self.map_frame_error(err))?;
        let mut remaining = bytes;
        while !remaining.is_empty() {
            if let Some(frame) = self
                .frame
                .try_next_direct_frame(&mut remaining)
                .map_err(|err| self.map_frame_error(err))?
            {
                self.consume_frame_data(frame.event, Cow::Borrowed(frame.data))?;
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
        // Coalesce ReplyProgress Mutex lock & excerpt update to once per incoming network chunk.
        if let Some(pub_reply) = &mut self.public_reply {
            pub_reply.flush();
        }
        self.update_live_preview();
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
                    pub_reply.observe_item_buffered(index as usize, buf, false);
                }
            } else {
                pub_reply.unbind_item_buffered();
            }
        }
        if !piece.is_empty() {
            self.last_json_preview_block = Some(index);
            self.substantive_events = self.substantive_events.saturating_add(1);
        }
        Ok(())
    }
    fn observe_error(&mut self, v: &Value, raw: Vec<u8>) {
        self.public_reply = None;
        self.cancellation.clear_live_preview();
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
                    self.public_reply = None;
                    self.cancellation.clear_live_preview();
                    self.diagnostic = Some(
                        StreamDiagnostic::new(
                            "event",
                            Some(self.events),
                            "reported_model_mismatch",
                        )
                        .with_event_type(Some("message_start"))
                        .with_field("model"),
                    );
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
                        if kind == "redacted_thinking" {
                            if block
                                .get("data")
                                .is_some_and(|d| !d.is_string() && !d.is_null())
                            {
                                return Err(self.protocol("event", "invalid_redacted_thinking_data"));
                            }
                            if let Some(data) = block["data"].as_str() {
                                let Some(next_total) = self
                                    .total_redacted_thinking_bytes
                                    .checked_add(data.len())
                                    .filter(|&len| len <= sse::MAX_CARRIER_TEXT_BYTES)
                                else {
                                    return Err(self.limit(
                                        "event",
                                        Some("content_block_start"),
                                        "reasoning_text_bytes",
                                    ));
                                };
                                self.total_redacted_thinking_bytes = next_total;
                            }
                        }
                        if kind == "text" {
                            let initial = block["text"].as_str().unwrap_or_default();
                            self.total_text_bytes += initial.len();
                            self.text_buffers.insert(index, preallocated_buffer(initial));
                            self.text_rep_check.insert(index, 0);
                            if !initial.is_empty() {
                                self.last_text_preview_block = Some(index);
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
                            if !initial_thinking.is_empty() {
                                self.last_thinking_preview_block = Some(index);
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
                        if !piece.is_empty() {
                            self.last_text_preview_block = Some(index);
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
                        if !piece.is_empty() {
                            self.last_thinking_preview_block = Some(index);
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
                let has_thinking_block = self.blocks.values().any(|b| b["type"] == "thinking");
                let block = self.blocks.get_mut(&index).ok_or(Failure::Protocol)?;
                if !self.closed.insert(index) { return Err(Failure::Protocol); }
                self.partial_rep_check.remove(&index);
                self.text_rep_check.remove(&index);
                self.thinking_rep_check.remove(&index);
                if let Some(text) = self.text_buffers.remove(&index) {
                    if self.last_text_preview_block == Some(index)
                        && !has_thinking_block
                        && !text.is_empty()
                    {
                        self.live_preview
                            .capture_reasoning_tail(&self.cancellation, &text);
                    }
                    block["text"] = Value::String(text);
                }
                if let Some(thinking) = self.thinking_buffers.remove(&index) {
                    if !thinking.is_empty() {
                        self.live_preview
                            .capture_reasoning_tail(&self.cancellation, &thinking);
                    }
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
                    if self.tool_use_blocks == 1 {
                        if let Some(pub_reply) = &mut self.public_reply {
                            pub_reply.observe_item_buffered(index as usize, &effective, true);
                        }
                    }
                    self.raw_inputs.insert(index, effective);
                }
                if self.last_json_preview_block == Some(index) {
                    self.last_json_preview_block = None;
                }
                if self.last_text_preview_block == Some(index) {
                    self.last_text_preview_block = None;
                }
                if self.last_thinking_preview_block == Some(index) {
                    self.last_thinking_preview_block = None;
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
                    match self.stop_reason.as_deref() {
                        None => {
                            self.stop_reason = Some(reason.into());
                        }
                        Some(prev) if prev == reason => {}
                        Some(prev) => {
                            if prev == "tool_use" {
                                self.stop_reason = Some(reason.into());
                            }
                            self.diagnostic = Some(
                                StreamDiagnostic::new(
                                    "message_delta",
                                    Some(self.events),
                                    "conflicting_stop_reason",
                                )
                                .with_event_type(Some("message_delta"))
                                .with_field("stop_reason"),
                            );
                            return Err(Failure::Protocol);
                        }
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
        self.usage.input_tokens = if let Some(raw_input) = self.raw_input_tokens {
            let total_input = raw_input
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
            self.public_reply = None;
            self.cancellation.clear_live_preview();
            self.diagnostic = Some(StreamDiagnostic::new(
                "stream_eof",
                None,
                "eof_unfinished_or_uncompleted",
            ));
            return Err(Failure::Protocol);
        }
        match self.stop_reason.as_deref() {
            Some("tool_use") => {}
            Some("max_tokens") => {
                self.public_reply = None;
                self.cancellation.clear_live_preview();
                self.diagnostic = Some(
                    StreamDiagnostic::new(
                        "message_delta",
                        Some(self.events),
                        "stop_reason_max_tokens",
                    )
                    .with_field("stop_reason")
                    .with_incomplete_reason("max_output_tokens"),
                );
                return Err(Failure::RemoteFailure);
            }
            Some("model_context_window_exceeded") => {
                self.public_reply = None;
                self.cancellation.clear_live_preview();
                self.diagnostic = Some(
                    StreamDiagnostic::new(
                        "message_delta",
                        Some(self.events),
                        "stop_reason_context_window_exceeded",
                    )
                    .with_field("stop_reason")
                    .with_incomplete_reason("context_length_exceeded"),
                );
                return Err(Failure::RemoteFailure);
            }
            Some("refusal") => {
                self.public_reply = None;
                self.cancellation.clear_live_preview();
                self.diagnostic = Some(
                    StreamDiagnostic::new(
                        "message_delta",
                        Some(self.events),
                        "stop_reason_refusal",
                    )
                    .with_field("stop_reason")
                    .with_incomplete_reason("content_filter"),
                );
                return Err(Failure::RemoteFailure);
            }
            Some("pause_turn") => {
                self.public_reply = None;
                self.cancellation.clear_live_preview();
                self.diagnostic = Some(
                    StreamDiagnostic::new(
                        "message_delta",
                        Some(self.events),
                        "stop_reason_pause_turn",
                    )
                    .with_field("stop_reason")
                    .with_incomplete_reason("pause_turn"),
                );
                return Err(Failure::RemoteFailure);
            }
            Some("end_turn") => {
                self.public_reply = None;
                self.cancellation.clear_live_preview();
                self.diagnostic = Some(
                    StreamDiagnostic::new(
                        "message_delta",
                        Some(self.events),
                        "stop_reason_end_turn",
                    )
                    .with_field("stop_reason"),
                );
                return Err(Failure::RemoteFailure);
            }
            Some("stop_sequence") => {
                self.public_reply = None;
                self.cancellation.clear_live_preview();
                self.diagnostic = Some(
                    StreamDiagnostic::new(
                        "message_delta",
                        Some(self.events),
                        "stop_reason_stop_sequence",
                    )
                    .with_field("stop_reason"),
                );
                return Err(Failure::RemoteFailure);
            }
            _ => {
                self.public_reply = None;
                self.cancellation.clear_live_preview();
                self.diagnostic = Some(
                    StreamDiagnostic::new(
                        "message_delta",
                        Some(self.events),
                        "stop_reason_unsupported",
                    )
                    .with_field("stop_reason"),
                );
                return Err(Failure::RemoteFailure);
            }
        }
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

#[cfg(test)]
mod tests {
    use super::super::{json_object_schema, AccessMode, DEFAULT_ANTHROPIC_MAX_OUTPUT_TOKENS};
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn anthropic_breakpoint_selection_prioritizes_tray_3_before_shared_commission() {
        let contract = "HOST_CONTRACT_AND_SCHEMA";
        let work_static = "\n{\"host_working_directory\":\"/repo\",\"work\":{\"id\":\"w1\"},\"core_tool_cards\":[{\"name\":\"workspace.open\"}],";
        let identity_t1 = "\"identity\":{\"id\":\"alice\"},\"tray_1_compass\":{\"goal\":\"ship\"},";
        let tray_3 = "\"tray_3_chosen_pages\":{\"selected_resources\":[{\"id\":\"r1\",\"text\":\"large_pinned_doc\"}],\"available_tools\":[]},";
        let shared_comm_a = "\"shared_commission\":{\"controls\":{},\"outcomes\":[{\"id\":\"o1\"}],";
        let shared_comm_b_t2_stable = "\"recent_web_evidence\":[],\"workspace_file_heads\":[]},\"tray_2_commission\":{\"persona_control\":{},";
        let volatile_tail = "\"participation\":{\"turn\":7},\"invocation\":\"inv-1\",\"now_unix\":1766670000}}";

        let prompt = format!(
            "{contract}{work_static}{identity_t1}{tray_3}{shared_comm_a}{shared_comm_b_t2_stable}{volatile_tail}"
        );
        let b_contract = contract.len();
        let b_work = b_contract + work_static.len();
        let b_id_t1 = b_work + identity_t1.len();
        let b_tray3 = b_id_t1 + tray_3.len();
        let b_sc_a = b_tray3 + shared_comm_a.len();
        let b_stable = b_sc_a + shared_comm_b_t2_stable.len();

        let checkpoints = [b_work, b_id_t1, b_tray3, b_sc_a, b_stable];
        let payload = body(
            &AccessMode::AnthropicApiKey.wire_profile(),
            "claude-sonnet-4-5",
            "medium",
            &prompt,
            Some(b_contract),
            Some(b_stable),
            &checkpoints,
            &[],
            None,
            &json_object_schema(),
            Some(DEFAULT_ANTHROPIC_MAX_OUTPUT_TOKENS),
        )
        .unwrap();

        let sys_bps = payload["system"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|b| b.get("cache_control").is_some())
            .count();
        assert_eq!(sys_bps, 1);

        let blocks = payload["messages"][0]["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 6);
        // Chunk 0 (`core_tool_cards`), chunk 2 (`tray_3_chosen_pages` right before `shared_commission`),
        // and chunk 4 (final stable chunk) get breakpoints; chunk 3 (after `shared_commission`) does NOT.
        assert!(blocks[0].get("cache_control").is_some());
        assert!(blocks[1].get("cache_control").is_none());
        assert!(blocks[2].get("cache_control").is_some());
        assert!(blocks[2]["text"].as_str().unwrap().contains("tray_3_chosen_pages"));
        assert!(blocks[3]["text"].as_str().unwrap().starts_with("\"shared_commission\":"));
        assert!(blocks[3].get("cache_control").is_none());
        assert!(blocks[4].get("cache_control").is_some());
        assert!(blocks[5].get("cache_control").is_none());

        let user_bps = blocks
            .iter()
            .filter(|b| b.get("cache_control").is_some())
            .count();
        assert_eq!(sys_bps + user_bps, MAX_CACHE_BREAKPOINTS);
    }

    #[test]
    fn anthropic_breakpoint_selection_with_two_remaining_skips_post_shared_commission() {
        let chunks = [
            "work_static_core_tool_cards,",
            "\"identity\":{\"id\":\"alice\"},\"tray_1_compass\":{},",
            "\"tray_3_chosen_pages\":{\"selected_resources\":[]},",
            "\"shared_commission\":{\"outcomes\":[]},",
            "\"tray_2_commission\":{\"persona_control\":{},",
            "\"participation\":{}}",
        ];
        let selected = select_cache_breakpoint_indices(&chunks, 5, 2);
        assert_eq!(selected, BTreeSet::from([0, 2]));
    }

    #[test]
    fn anthropic_multi_turn_history_strips_stale_cache_control_to_stay_at_most_4() {
        let profile = AccessMode::AnthropicApiKey.wire_profile();
        // History carries 5 stale cache_control blocks from earlier turns.
        let history: InputHistory = serde_json::from_value(json!({
            "format": "selected-messages-input-history-v1",
            "model": "claude-sonnet-4-5",
            "transport_profile": profile.id,
            "turns": ["inv-1", "inv-2"],
            "items": [
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "t1a", "cache_control": {"type": "ephemeral"}},
                        {"type": "text", "text": "t1b", "cache_control": {"type": "ephemeral"}}
                    ]
                },
                {
                    "role": "assistant",
                    "content": [
                        {"type": "text", "text": "a1", "cache_control": {"type": "ephemeral"}}
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": "t2a", "cache_control": {"type": "ephemeral"}},
                        {"type": "text", "text": "t2b", "cache_control": {"type": "ephemeral"}}
                    ]
                },
                {
                    "role": "assistant",
                    "content": [
                        {"type": "text", "text": "a2"}
                    ]
                }
            ]
        }))
        .unwrap();

        let prompt = "SYSTEM_PREFIX{\"a\":1,\"b\":2,\"c\":3,\"d\":4}";
        let b_sys = "SYSTEM_PREFIX".len();
        let b1 = b_sys + 7;
        let b2 = b1 + 6;
        let b3 = b2 + 6;
        let payload = body(
            &profile,
            "claude-sonnet-4-5",
            "medium",
            prompt,
            Some(b_sys),
            Some(b3),
            &[b1, b2, b3],
            &[],
            Some(&history),
            &json_object_schema(),
            Some(DEFAULT_ANTHROPIC_MAX_OUTPUT_TOKENS),
        )
        .unwrap();

        let sys_bps = payload["system"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|b| b.get("cache_control").is_some())
            .count();
        let msg_bps: usize = payload["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                m["content"]
                    .as_array()
                    .map_or(0, |arr| arr.iter().filter(|b| b.get("cache_control").is_some()).count())
            })
            .sum();
        assert_eq!(sys_bps, 1);
        assert!(
            sys_bps + msg_bps <= MAX_CACHE_BREAKPOINTS,
            "total cache_control blocks ({}) exceeded Anthropic cap {}",
            sys_bps + msg_bps,
            MAX_CACHE_BREAKPOINTS
        );
        // Stale breakpoints on earlier history turns were stripped.
        assert!(payload["messages"][0]["content"][0].get("cache_control").is_none());
        assert!(payload["messages"][0]["content"][1].get("cache_control").is_none());
        assert!(payload["messages"][1]["content"][0].get("cache_control").is_none());
    }

    #[test]
    fn messages_redacted_thinking_exceeding_limit_is_rejected() {
        let cancel = Cancellation::default();
        let mut stream = Messages::new("claude-sonnet-4-5", &cancel, "inv-rt", "medium");
        let start = format!(
            "event: message_start\ndata: {}\n\n",
            json!({
                "type": "message_start",
                "message": {
                    "id": "msg_01",
                    "type": "message",
                    "role": "assistant",
                    "model": "claude-sonnet-4-5",
                    "content": [],
                    "usage": {"input_tokens": 10, "output_tokens": 1}
                }
            })
        );
        stream.push(start.as_bytes()).unwrap();

        let huge_data = "X".repeat(sse::MAX_CARRIER_TEXT_BYTES + 1);
        let block_start = format!(
            "event: content_block_start\ndata: {}\n\n",
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "redacted_thinking", "data": huge_data}
            })
        );
        assert_eq!(stream.push(block_start.as_bytes()), Err(Failure::Limit));
        assert_eq!(
            stream.diagnostic.as_ref().and_then(|d| d.field),
            Some("reasoning_text_bytes")
        );
    }

    #[test]
    fn messages_decision_v5_live_public_reply_and_context_window_stop_reason() {
        // DecisionV5 live streaming through Messages input_json_delta fast path.
        let cancel = Cancellation::with_public_reply("inv-msg-v5");
        let mut stream = Messages::new("claude-sonnet-4-5", &cancel, "inv-msg-v5", "medium");
        let events = [
            format!(
                "event: message_start\ndata: {}\n\n",
                json!({
                    "type": "message_start",
                    "message": {
                        "id": "msg_v5",
                        "type": "message",
                        "role": "assistant",
                        "model": "claude-sonnet-4-5",
                        "content": [],
                        "usage": {"input_tokens": 10, "output_tokens": 1}
                    }
                })
            ),
            format!(
                "event: content_block_start\ndata: {}\n\n",
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {"type": "tool_use", "id": "toolu_1", "name": TOOL, "input": {}}
                })
            ),
            format!(
                "event: content_block_delta\ndata: {}\n\n",
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "input_json_delta", "partial_json": r#"{"version":5,"invocation":"inv-msg-v5","reply":"Hello v5"}"#}
                })
            ),
            format!(
                "event: content_block_stop\ndata: {}\n\n",
                json!({"type": "content_block_stop", "index": 0})
            ),
            format!(
                "event: message_delta\ndata: {}\n\n",
                json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 12}})
            ),
            format!(
                "event: message_stop\ndata: {}\n\n",
                json!({"type": "message_stop"})
            ),
        ];
        for ev in events {
            stream.push(ev.as_bytes()).unwrap();
        }
        let (_, live) = cancel.public_reply_since(0).expect("v5 live reply");
        assert_eq!(live, Some(("Hello v5".to_owned(), false)));
        let finished = stream.finish().unwrap();
        assert!(finished.contains("Hello v5"));

        // `model_context_window_exceeded` stop_reason maps to context_length_exceeded.
        let cancel2 = Cancellation::default();
        let mut ctx_stream = Messages::new("claude-sonnet-4-5", &cancel2, "inv-ctx", "medium");
        for ev in [
            format!(
                "event: message_start\ndata: {}\n\n",
                json!({
                    "type": "message_start",
                    "message": {
                        "id": "msg_ctx",
                        "type": "message",
                        "role": "assistant",
                        "model": "claude-sonnet-4-5",
                        "content": [],
                        "usage": {"input_tokens": 1000, "output_tokens": 1}
                    }
                })
            ),
            format!(
                "event: message_delta\ndata: {}\n\n",
                json!({"type": "message_delta", "delta": {"stop_reason": "model_context_window_exceeded"}, "usage": {"output_tokens": 1}})
            ),
            format!(
                "event: message_stop\ndata: {}\n\n",
                json!({"type": "message_stop"})
            ),
        ] {
            ctx_stream.push(ev.as_bytes()).unwrap();
        }
        assert_eq!(ctx_stream.finish(), Err(Failure::RemoteFailure));
        assert_eq!(
            ctx_stream.diagnostic.as_ref().and_then(|d| d.incomplete_reason),
            Some("context_length_exceeded")
        );
    }
}
