//! Explicitly selected provider history, with complete output items. Opaque bodies
//! stay in host records and the provider payload, never in ordinary diagnostics.
use super::*;

const FORMAT: &str = "selected-responses-input-history-v1";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputHistory {
    format: String,
    model: String,
    transport_profile: String,
    turns: Vec<String>,
    /// These turns retain their entire output, but not their original input.
    /// Absent for full-turn histories, preserving their exact audited encoding.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    input_omitted_turns: Vec<String>,
    items: Vec<Value>,
}

impl fmt::Debug for InputHistory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("InputHistory([PRIVATE])")
    }
}

impl InputHistory {
    pub(crate) fn validate(&self, model: &str) -> Result<(), Failure> {
        let expected = if self.transport_profile == AccessMode::AnthropicApiKey.profile() {
            "selected-messages-input-history-v1"
        } else if self.transport_profile == AccessMode::GeminiApiKey.profile() {
            "selected-gemini-input-history-v1"
        } else if is_chat_completions_profile(&self.transport_profile) {
            "selected-chat-input-history-v1"
        } else {
            FORMAT
        };
        if self.format != expected || self.model != model || self.turns.is_empty()
            || self.items.is_empty() || !self.turns.iter().all(|turn| identifier(turn))
            || self.turns.iter().collect::<BTreeSet<_>>().len() != self.turns.len()
            || self.input_omitted_turns.iter().collect::<BTreeSet<_>>().len() != self.input_omitted_turns.len()
            || self.input_omitted_turns.iter().any(|turn| !self.turns.contains(turn))
            || (!self.input_omitted_turns.is_empty() && !supports_output_continuation(&self.transport_profile)) {
            return Err(Failure::Configuration);
        }
        Ok(())
    }

    pub(crate) fn input_bytes(&self) -> Result<usize, Failure> {
        Ok(encoded(&self.items)?.len())
    }

    pub(crate) fn metadata(&self) -> Result<Value, Failure> {
        let bytes = encoded(self)?;
        let parts: Vec<_> = self
            .items
            .iter()
            .flat_map(|item| {
                item["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .chain(item["parts"].as_array().into_iter().flatten())
            })
            .collect();
        let images = parts
            .iter()
            .filter(|part| {
                matches!(
                    part["type"].as_str(),
                    Some("input_image" | "image" | "image_url")
                ) || part.get("inlineData").is_some()
            })
            .count();
        let retained_items: Vec<_> = self.items.iter().chain(parts.iter().copied()).collect();
        let mut metadata = json!({
            "format":self.format,"sha256":digest(&bytes),"source_model":self.model,
            "transport_profile":self.transport_profile,
            "last_invocation":self.turns.last(),"turns":self.turns.len(),
            "input_items":self.items.len(),"serialized_input_utf8_bytes":self.input_bytes()?,
            "retained_utf8_bytes":bytes.len(),"image_parts":images,
            "reasoning_items":retained_items.iter().filter(|item| {
                matches!(item["type"].as_str(), Some("reasoning" | "thinking" | "redacted_thinking"))
                    || item["thought"].as_bool() == Some(true)
            }).count(),
            "web_search_items":retained_items.iter().filter(|item| item["type"] == "web_search_call").count(),
            "items_with_encrypted_content":retained_items.iter().filter(|item|
                (item["type"] == "reasoning" && item["encrypted_content"].as_str().is_some_and(|text| !text.is_empty()))
                || (item["type"] == "redacted_thinking" && item["data"].as_str().is_some_and(|text| !text.is_empty()))).count(),
            "rendered_tokens":"provider_observed_only",
            "scope":"Complete explicitly selected earlier request/output history, including assistant phases and captured images. Serialized bytes are not a token estimate. Item supply does not establish that the provider rendered opaque reasoning, adopted any historical proposal, or improved the work."
        });
        if !self.input_omitted_turns.is_empty() {
            metadata["input_omitted_turns"] = json!(self.input_omitted_turns);
            metadata["scope"] = json!("Explicitly selected complete provider outputs and any retained full-turn inputs. The listed input_omitted_turns contain every completed output item and any carrier acknowledgment, without their original prompt, input images or earlier separate provider history. Current character and native context are supplied separately. Original inputs and full provenance remain retained in the audit. Serialized bytes are not token estimates, and item supply does not establish useful reasoning reuse, execution or task progress.");
        }
        Ok(metadata)
    }

    pub(super) fn items(&self, model: &str, profile: &WireProfile) -> Result<Vec<Value>, Failure> {
        self.validate(model)?;
        if self.transport_profile != profile.id { return Err(Failure::Configuration); }
        Ok(self.items.clone())
    }
}

/// Native Messages and Chat Completions require their original user/assistant
/// conversation. Do not invent a user message to make an output-only history
/// appear compatible.
pub(crate) fn supports_output_continuation(profile: &str) -> bool {
    AccessMode::ALL.into_iter().any(|mode| {
        !matches!(
            mode,
            AccessMode::AnthropicApiKey
                | AccessMode::LocalLlm
                | AccessMode::ColabCli
                | AccessMode::RemoteEndpoint
                | AccessMode::GeminiApiKey
                | AccessMode::Acp
        ) && mode.profile() == profile
    })
}
