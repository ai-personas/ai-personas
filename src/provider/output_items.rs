//! Exact completed provider items retained outside ordinary persona context.
//! Recording an opaque item neither selects it nor authorizes later replay.
use super::*;
use std::collections::BTreeMap;


pub(super) const MESSAGES_FORMAT: &str = "retained-messages-output-items-v1";
pub(super) const CHAT_COMPLETIONS_FORMAT: &str = "retained-chat-completions-output-items-v1";
pub(super) const GEMINI_FORMAT: &str = "retained-gemini-output-items-v1";
pub(super) const FORMAT: &str = "retained-responses-output-items-v1";

#[derive(Clone, Serialize)]
pub struct RetainedOutputItems {
    format: &'static str,
    terminal_reasoning: Option<Value>,
    terminal_output: Vec<Value>,
    completed_item_events: BTreeMap<usize, Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    decision_input_sha256: Option<String>,
}

impl fmt::Debug for RetainedOutputItems {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RetainedOutputItems([PRIVATE])")
    }
}

impl RetainedOutputItems {
    pub(super) fn capture_messages(output: Vec<Value>, raw_decision: Option<&str>) -> Self {
        Self {
            format: MESSAGES_FORMAT,
            terminal_reasoning: None,
            terminal_output: output,
            completed_item_events: BTreeMap::new(),
            decision_input_sha256: raw_decision.map(|text| digest(text.as_bytes())),
        }
    }
    pub(super) fn capture_chat_completions(raw_decision: &str, reasoning: Option<&str>) -> Self {
        Self {
            format: CHAT_COMPLETIONS_FORMAT,
            terminal_reasoning: reasoning
                .filter(|text| !text.is_empty())
                .map(|text| json!({"reasoning_content": text})),
            terminal_output: vec![json!({"role": "assistant", "content": raw_decision})],
            completed_item_events: BTreeMap::new(),
            decision_input_sha256: Some(digest(raw_decision.as_bytes())),
        }
    }
    pub(super) fn capture_gemini(raw_decision: &str, reasoning: Option<&str>) -> Self {
        let mut parts = Vec::new();
        if let Some(thought) = reasoning.filter(|text| !text.is_empty()) {
            parts.push(json!({"thought": true, "text": thought}));
        }
        parts.push(json!({"text": raw_decision}));
        Self {
            format: GEMINI_FORMAT,
            terminal_reasoning: reasoning
                .filter(|text| !text.is_empty())
                .map(|text| json!({"thought": text})),
            terminal_output: vec![json!({"role": "model", "parts": parts})],
            completed_item_events: BTreeMap::new(),
            decision_input_sha256: Some(digest(raw_decision.as_bytes())),
        }
    }
    pub(super) fn capture(
        response: &Value,
        output: &[Value],
        completed_item_events: BTreeMap<usize, Value>,
    ) -> Self {
        Self {
            format: FORMAT,
            terminal_reasoning: response.get("reasoning").cloned(),
            terminal_output: output.to_vec(),
            completed_item_events,
            decision_input_sha256: None,
        }
    }
}

/// Metadata only. Never project assistant text, reasoning summaries, encrypted
/// content, or item identifiers into diagnostics or the next persona input.
pub(crate) fn metadata_matches(value: &Value, recorded: &Value) -> bool {
    metadata(value).as_ref() == Some(recorded)
}

pub(crate) fn metadata(value: &Value) -> Option<Value> {
    if value["format"] != FORMAT
        && value["format"] != MESSAGES_FORMAT
        && value["format"] != CHAT_COMPLETIONS_FORMAT
        && value["format"] != GEMINI_FORMAT
    {
        return None;
    }
    let output = value["terminal_output"].as_array()?;
    let events = value["completed_item_events"].as_object()?;
    let count = |items: Vec<&Value>| {
        json!({
            "items":items.len(),
            "reasoning_items":items.iter().filter(|item| {
                matches!(item["type"].as_str(), Some("reasoning" | "thinking" | "redacted_thinking"))
                    || item["parts"].as_array().is_some_and(|parts| {
                        parts.iter().any(|part| part["thought"].as_bool() == Some(true))
                    })
            }).count(),
            "web_search_items":items.iter().filter(|item| item["type"] == "web_search_call").count(),
            "items_with_encrypted_content":items.iter().filter(|item| {
                (item["type"] == "reasoning"
                    && item["encrypted_content"].as_str().is_some_and(|text| !text.is_empty()))
                    || (item["type"] == "redacted_thinking"
                        && item["data"].as_str().is_some_and(|text| !text.is_empty()))
            }).count()
        })
    };
    let bytes = serde_json::to_vec(value).ok()?;
    let context = value["terminal_reasoning"]["context"].as_str();
    Some(json!({
        "format":value["format"],
        "sha256":digest(&bytes),
        "serialized_utf8_bytes":bytes.len(),
        "terminal_output":count(output.iter().collect()),
        "completed_item_events":count(events.values().collect()),
        "reported_reasoning_context":match context {
            Some("current_turn") => Some("current_turn"),
            Some("all_turns") => Some("all_turns"),
            Some(_) => Some("unrecognized"),
            None => None,
        },
        "availability":"private_terminal_only",
        "replay_performed_by_retention":false,
        "scope":"Exact completed response output and completed item-event snapshots are retained separately. Counts can describe the same items in both snapshots; they are not additive. Retention proves neither replayability, provider-side reuse, local Decision adoption nor behavioral benefit. No item body is supplied here."
    }))
}
