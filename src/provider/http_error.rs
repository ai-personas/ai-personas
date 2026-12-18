//! HTTP failure metadata and credential-redacted structured explanations.
use super::*;

#[derive(Clone, Debug, Serialize)]
pub struct Diagnostic {
    pub body_bytes_observed: usize,
    pub body_sha256: String,
    pub body_complete: bool,
    pub json_observed: bool,
    pub error_type: Option<&'static str>,
    pub error_code: Option<&'static str>,
    pub unsupported_parameter: Option<&'static str>,
    /// Structured provider explanation, with request credentials removed.
    pub message: Option<String>,
    pub message_redacted: bool,
}

const MAX_CAPTURE_BYTES: usize = 256 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 2 * 1024 * 1024;

pub(super) struct Capture {
    bytes: Vec<u8>,
    observed: usize,
    truncated: bool,
    hash: Sha256,
    secrets: [Secret; 2],
    private_input: bool,
}

impl Capture {
    pub fn new(secrets: [Secret; 2], private_input: bool) -> Self {
        Self {
            bytes: Vec::new(),
            observed: 0,
            truncated: false,
            hash: Sha256::new(),
            secrets,
            private_input,
        }
    }

    /// Buffers up to `MAX_CAPTURE_BYTES` for structured JSON diagnostics while
    /// hashing up to `MAX_ERROR_BODY_BYTES`. Returns `false` once the stream
    /// exceeds `MAX_ERROR_BODY_BYTES` so callers stop reading unbounded errors.
    pub fn push(&mut self, bytes: &[u8]) -> bool {
        let remaining_stream = MAX_ERROR_BODY_BYTES.saturating_sub(self.observed);
        let accepted = bytes.len().min(remaining_stream);
        if accepted > 0 {
            let chunk = &bytes[..accepted];
            self.hash.update(chunk);
            self.observed += accepted;
            let remaining_buf = MAX_CAPTURE_BYTES.saturating_sub(self.bytes.len());
            if remaining_buf > 0 {
                let copy = chunk.len().min(remaining_buf);
                self.bytes.extend_from_slice(&chunk[..copy]);
            }
            if self.bytes.len() < self.observed {
                self.truncated = true;
            }
        }
        if bytes.len() > accepted {
            self.truncated = true;
            return false;
        }
        true
    }

    pub fn diagnostic(&self, complete: bool, is_colab: bool) -> Diagnostic {
        let complete = complete && !self.truncated;
        let mut result = Diagnostic {
            body_bytes_observed: self.observed,
            body_sha256: hex::encode(self.hash.clone().finalize()),
            body_complete: complete,
            json_observed: false,
            error_type: None,
            error_code: None,
            unsupported_parameter: None,
            message: None,
            message_redacted: false,
        };
        if !complete { return result; }
        let Ok(value) = serde_json::from_slice::<Value>(&self.bytes) else { return result; };
        result.json_observed = true;
        // Responses standalone error events can use flat code/message fields;
        // HTTP and streaming routes use nested `error` or `response.error`.
        let error = value
            .get("error")
            .filter(|error| error.is_object())
            .or_else(|| {
                value
                    .get("response")
                    .and_then(|r| r.get("error"))
                    .filter(|error| error.is_object())
            })
            .unwrap_or(&value);
        // OpenRouter often wraps the upstream provider error JSON string inside `error.metadata.raw`.
        let metadata_raw_str = error
            .get("metadata")
            .and_then(|m| m.get("raw"))
            .and_then(Value::as_str);
        let metadata_raw_val = metadata_raw_str
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
        let raw_error = metadata_raw_val.as_ref().map(|v| {
            v.get("error")
                .filter(|e| e.is_object())
                .unwrap_or(v)
        });

        let primary_msg = error["message"]
            .as_str()
            .or_else(|| value["detail"].as_str())
            .or_else(|| value["error"].as_str());
        let upstream_msg = raw_error
            .and_then(|e| e["message"].as_str().or_else(|| e["detail"].as_str()))
            .or(metadata_raw_str);
        let combined_raw_message: Option<String> = match (primary_msg, upstream_msg) {
            (Some(msg), Some(up))
                if msg.eq_ignore_ascii_case("Provider returned error")
                    && !up.trim().is_empty() =>
            {
                Some(format!("{msg}: {}", up.trim()))
            }
            (Some(msg), _) => Some(msg.to_owned()),
            (None, Some(up)) if !up.trim().is_empty() => Some(up.trim().to_owned()),
            (None, _) => None,
        };
        if let Some(mut message) = combined_raw_message.clone() {
            // A provider can echo a fragment of an opaque input item. Keep the
            // response digest and structural error fields; never expose such
            // partial item bodies through ordinary recovery diagnostics.
            if self.private_input {
                message = "[Provider explanation withheld for a request containing private continuation items]".into();
                result.message_redacted = true;
            } else {
                for secret in &self.secrets {
                    if !secret.expose().is_empty() && message.contains(secret.expose()) {
                        message = message.replace(secret.expose(), "[REDACTED]");
                        result.message_redacted = true;
                    }
                }
                let extra: Vec<&str> = self
                    .secrets
                    .iter()
                    .map(Secret::expose)
                    .filter(|s| !s.is_empty())
                    .collect();
                let live = crate::secret_hygiene::collect_live_secrets(&extra);
                let scrubbed = crate::secret_hygiene::redact_text(&message, &live);
                if scrubbed.redacted_count > 0 || scrubbed.text != message {
                    message = scrubbed.text;
                    result.message_redacted = true;
                }
            }
            result.message = Some(message);
        }

        let raw_type_str = error["type"]
            .as_str()
            .or_else(|| raw_error.and_then(|e| e["type"].as_str()));
        result.error_type = match raw_type_str {
            Some(
                "unavailable_error"
                | "ServiceUnavailableError"
                | "EngineDeadError"
                | "TimeoutError"
                | "ReadTimeout"
                | "GatewayTimeout"
                | "APITimeoutError"
                | "RequestTimeout"
                | "ConnectionError"
                | "APIConnectionError"
                | "BadGateway",
            ) => Some("service_unavailable_error"),
            Some("OverloadedError") => Some("overloaded_error"),
            Some("runtime_disconnected" | "colab_runtime_disconnected" | "proxy_error")
                if is_colab =>
            {
                Some("service_unavailable_error")
            }
            Some("BadRequestError" | "bad_request_error") => Some("invalid_request_error"),
            Some("NotFoundError") => Some("not_found_error"),
            Some("InternalServerError") => Some("server_error"),
            Some("compute_units_exhausted") if is_colab => Some("insufficient_quota"),
            other => error_classify::classify_error_type_str(other),
        };

        let raw_code_str = error["code"]
            .as_str()
            .or_else(|| raw_error.and_then(|e| e["code"].as_str()));
        result.error_code = match raw_code_str {
            Some("compute_units_exhausted") if is_colab => Some("insufficient_quota"),
            other => error_classify::classify_error_code_str(other),
        };

        // OpenRouter and some gateways emit integer error codes (402, 429, 502, 503, etc.).
        let int_code = error["code"]
            .as_u64()
            .or_else(|| raw_error.and_then(|e| e["code"].as_u64()));
        if let Some(code) = int_code {
            if let Some((mapped_type, mapped_code)) = error_classify::classify_http_status(code) {
                if result.error_type.is_none() {
                    result.error_type = Some(mapped_type);
                }
                if result.error_code.is_none() {
                    result.error_code = mapped_code;
                }
            }
        }

        let all_messages: Vec<&str> = [
            value["detail"].as_str(),
            value["error"].as_str(),
            error["message"].as_str(),
            raw_error.and_then(|e| e["message"].as_str()),
            metadata_raw_str,
        ]
        .into_iter()
        .flatten()
        .collect();

        // Normalize Anthropic, OpenRouter, LocalLLM, vLLM, and Colab context-length-exceeded errors.
        let context_exceeded_msg = all_messages
            .iter()
            .copied()
            .any(is_context_length_exceeded_message);
        if error_classify::is_context_length_overflow(result.error_type, result.error_code, None)
            || context_exceeded_msg
        {
            result.error_code = Some("context_length_exceeded");
        }

        if is_colab {
            // Normalize Google Colab compute-unit / accelerator usage-limit exhaustion to insufficient_quota.
            let colab_quota_exhausted = raw_type_str == Some("compute_units_exhausted")
                || raw_code_str == Some("compute_units_exhausted")
                || all_messages
                    .iter()
                    .copied()
                    .any(is_colab_quota_exhausted_message);
            if colab_quota_exhausted {
                result.error_code = Some("insufficient_quota");
                result.error_type = Some("insufficient_quota");
            }

            // Normalize Google Colab OAuth2/ADC/keyring/scope/entitlement errors so
            // proxy-wrapped HTTP 502 payloads are never misclassified as transient.
            if result.error_code != Some("insufficient_quota")
                && result.error_type != Some("insufficient_quota")
                && result.error_code != Some("context_length_exceeded")
            {
                if all_messages
                    .iter()
                    .copied()
                    .any(is_colab_auth_error_message)
                {
                    result.error_type = Some("authentication_error");
                } else if all_messages
                    .iter()
                    .copied()
                    .any(is_colab_permission_error_message)
                {
                    result.error_type = Some("permission_error");
                }
            }

            // Normalize Google Colab runtime/kernel/tunnel disconnects and crashed vLLM engines.
            let colab_runtime_disconnected = all_messages
                .iter()
                .copied()
                .any(is_colab_runtime_disconnected_message);
            if colab_runtime_disconnected
                && result.error_code != Some("insufficient_quota")
                && result.error_type != Some("insufficient_quota")
                && result.error_code != Some("context_length_exceeded")
                && result.error_type != Some("authentication_error")
                && result.error_type != Some("permission_error")
            {
                result.error_type = Some("service_unavailable_error");
            }
        }

        // Classify transient transport/gateway/timeout failures (502/503/504, reset,
        // premature EOF, bridge timeouts) as retryable `service_unavailable_error`
        // rather than unrecognized or rate-limit errors.
        if matches!(result.error_type, None | Some("unrecognized"))
            && result.error_code != Some("insufficient_quota")
            && result.error_code != Some("context_length_exceeded")
            && result.error_code != Some("rate_limit_exceeded")
            && all_messages
                .iter()
                .copied()
                .any(is_transient_transport_error_message)
        {
            result.error_type = Some("service_unavailable_error");
        }

        if result.error_type == Some("not_found_error")
            && result.error_code.is_none()
            && all_messages.iter().any(|m| {
                let lower = m.to_ascii_lowercase();
                lower.contains("model")
                    && (lower.contains("does not exist") || lower.contains("not found"))
            })
        {
            result.error_code = Some("model_not_found");
        }

        // OpenRouter daily free-tier 429s are quota exhaustion, not transient backoff.
        let is_rate_limited = int_code == Some(429)
            || result.error_type == Some("rate_limit_error")
            || result.error_code == Some("rate_limit_exceeded");
        if is_rate_limited
            && all_messages.iter().any(|m| {
                let lower = m.to_ascii_lowercase();
                lower.contains("free-models-per-day")
                    || (lower.contains("free model") && lower.contains("per day"))
                    || (lower.contains("rate limit exceeded") && lower.contains("per-day"))
                    || lower.contains("daily free limit")
            })
        {
            result.error_code = Some("insufficient_quota");
            result.error_type = Some("insufficient_quota");
        }

        const PARAMETERS: &[&str] = &[
            "model", "store", "stream", "instructions", "input", "reasoning", "text",
            "prompt_cache_options", "prompt_cache_breakpoint", "prompt_cache_key",
            "prompt_cache_retention", "cache_control", "cache_prompt",
            "max_output_tokens", "temperature", "top_p",
        ];
        if matches!(result.error_code, Some("unsupported_parameter" | "unknown_parameter")) {
            result.unsupported_parameter = error_classify::known_label(
                error["param"]
                    .as_str()
                    .or_else(|| raw_error.and_then(|e| e["param"].as_str())),
                PARAMETERS,
            );
        }
        // The traditional ChatGPT route may use a JSON detail string instead
        // of the public API's error object. Recognize only complete fixed forms.
        for message in all_messages {
            for parameter in PARAMETERS {
                for prefix in ["Unsupported parameter: ", "Unknown parameter: ", "Unrecognized request argument supplied: "] {
                    if [format!("{prefix}{parameter}"), format!("{prefix}'{parameter}'"),
                        format!("{prefix}{parameter}."), format!("{prefix}'{parameter}'.")]
                        .iter().any(|form| form == message)
                    {
                        result.unsupported_parameter = Some(parameter);
                    }
                }
                if message == format!("{parameter} is not supported on this model") {
                    result.unsupported_parameter = Some(parameter);
                }
            }
        }
        result
    }
}

pub(super) fn is_context_length_exceeded_message(message: &str) -> bool {
    if error_classify::is_context_length_overflow_message(message) {
        return true;
    }
    let lower = message.to_ascii_lowercase();
    lower.contains("maximum model length")
        || lower.contains("max_model_len")
        || (lower.contains("max_tokens must be at least 1") && lower.contains("got "))
}

pub(super) fn is_colab_quota_exhausted_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("compute units exhausted")
        || lower.contains("compute_units_exhausted")
        || lower.contains("out of compute units")
        || lower.contains("insufficient compute units")
        || lower.contains("no compute units")
        || (lower.contains("compute unit")
            && (lower.contains("exhausted")
                || lower.contains("depleted")
                || lower.contains("insufficient")
                || lower.contains("limit")))
        || (lower.contains("usage limit")
            && (lower.contains("colab")
                || lower.contains("gpu backend")
                || lower.contains("tpu backend")
                || lower.contains("accelerator")))
}

pub(super) fn is_colab_auth_error_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("no valid default credentials")
        || lower.contains("no valid google application default credentials")
        || lower.contains("defaultcredentialserror")
        || lower.contains("to authorize colab-cli")
        || lower.contains("enter the authorization code")
        || lower.contains("not signed in to google colab")
        || lower.contains("invalid_grant")
        || lower.contains("invalid_token")
        || lower.contains("reauthentication is needed")
        || lower.contains("401 unauthorized")
        || lower.contains("401 client error")
        || lower.contains("http 401")
        || (lower.contains("keyring") && lower.contains("locked"))
}

pub(super) fn is_colab_permission_error_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("missing required scope")
        || lower.contains("403 forbidden")
        || lower.contains("403 client error")
        || lower.contains("http 403")
        || lower.contains("permission_denied")
        || lower.contains("backend rejected accelerator")
        || lower.contains("requires colab pro")
        || (lower.contains("terms of service")
            && !lower.contains("http 502")
            && !lower.contains("http 503")
            && !lower.contains("http 504")
            && !lower.contains("timed out"))
}

pub(super) fn is_colab_runtime_disconnected_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("runtime disconnected")
        || lower.contains("runtime was disconnected")
        || lower.contains("runtime has been disconnected")
        || lower.contains("runtime_disconnected")
        || lower.contains("kernel disconnected")
        || lower.contains("kernel died")
        || lower.contains("kernel is not alive")
        || lower.contains("tunnel disconnected")
        || lower.contains("tunnel closed")
        || lower.contains("enginedeaderror")
        || lower.contains("enginecore encountered an issue")
        || lower.contains("remote inference server unreachable")
        || lower.contains("colab kernel proxy failed to reach")
        || lower.contains("colab kernel returned no http response metadata")
        || lower.contains("colab kernel proxy is shutting down")
        || lower.contains("colab kernel execution timed out")
        || lower.contains("colab kernel execution failed")
        || lower.contains("timed out waiting for an available colab kernel slot")
        || lower.contains("timed out waiting for colab subprocess slot")
        || lower.contains("remote response stream ended prematurely")
        || lower.contains("connection was lost")
        || lower.contains("websocketconnectionclosedexception")
        || lower.contains("websockettimeoutexception")
        || (lower.contains("colab session")
            && (lower.contains("not found")
                || lower.contains("terminated")
                || lower.contains("lost")
                || lower.contains("unavailable")))
        || (lower.contains("colab runtime")
            && (lower.contains("disconnected")
                || lower.contains("terminated")
                || lower.contains("expired")
                || lower.contains("reclaimed")
                || lower.contains("preempted")
                || lower.contains("unreachable")
                || lower.contains("not running")))
        || (lower.contains("ssh tunnel")
            && (lower.contains("closed")
                || lower.contains("disconnected")
                || lower.contains("broken")
                || lower.contains("dropped")))
        || is_transient_transport_error_message(message)
}

pub(super) fn is_transient_transport_error_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("502 bad gateway")
        || lower.contains("http 502")
        || lower.contains("503 service unavailable")
        || lower.contains("http 503")
        || lower.contains("504 gateway timeout")
        || lower.contains("http 504")
        || lower.contains("bad gateway")
        || lower.contains("gateway timeout")
        || lower.contains("service unavailable")
        || lower.contains("connection reset by peer")
        || lower.contains("connection refused")
        || lower.contains("broken pipe")
        || lower.contains("premature eof")
        || lower.contains("unexpected eof")
        || lower.contains("read timed out")
        || lower.contains("readtimeout")
        || lower.contains("deadline exceeded")
        || (lower.contains("assign") && lower.contains("timed out"))
        || lower.contains("loading model")
}

/// Some routes report an input-field length rejection without the usual
/// context_length_exceeded code. Recognize the complete structured explanation,
/// not a guessed request ceiling or a substring in arbitrary provider output.
/// The caller must still bind the HTTP failure to its exact admitted request.
pub(crate) fn input_text_length_rejected(diagnostic: &Value) -> bool {
    if diagnostic["body_complete"] != true || diagnostic["json_observed"] != true {
        return false;
    }
    if diagnostic["error_type"] == "exceed_context_size_error"
        || diagnostic["error_code"] == "exceed_context_size_error"
    {
        return true;
    }
    if diagnostic["error_type"] != "invalid_request_error"
        || diagnostic["message_redacted"] != false
    {
        return false;
    }
    let number = |text: &str| -> Option<u64> {
        (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| text.parse().ok()).flatten()
    };
    let reported_lengths = || -> Option<(u64, u64)> {
        let message = diagnostic["message"].as_str()?;
        let rest = message.strip_prefix("Invalid 'input[")?;
        let (input_index, rest) = rest.split_once("].content[")?;
        let (content_index, rest) = rest.split_once(
            "].text': string too long. Expected a string with maximum length ")?;
        number(input_index)?;
        number(content_index)?;
        let (maximum, actual) = rest.split_once(", but got a string with length ")?;
        Some((number(maximum)?, number(actual.strip_suffix(" instead.")?)?))
    };
    reported_lengths().is_some_and(|(maximum, actual)| actual > maximum)
}
/// Recognize the observed, complete image-capacity refusal. The provider's
/// reported numbers remain evidence; they do not become application limits.
pub(crate) fn input_image_patch_rejection(diagnostic: &Value) -> Option<(u64, u64)> {
    if diagnostic["body_complete"] != true || diagnostic["json_observed"] != true
        || diagnostic["error_type"] != "invalid_request_error"
        || diagnostic["error_code"] != "invalid_value"
        || diagnostic["message_redacted"] != false
    {
        return None;
    }
    let number = |text: &str| -> Option<u64> {
        (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| text.parse().ok()).flatten()
    };
    let rest = diagnostic["message"].as_str()?
        .strip_prefix("The image you provided requires ")?;
    let (required, maximum) = rest.split_once(
        " patches after processing, exceeding the limit of ")?;
    let required = number(required)?;
    let maximum = number(maximum.strip_suffix(". Please resize the image and try again.")?)?;
    (required > maximum).then_some((required, maximum))
}
