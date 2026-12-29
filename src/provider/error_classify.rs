//! Shared provider error classification: allowlisted error types and codes,
//! canonical HTTP status mapping, and context-length overflow detection.
use super::digest;
use serde_json::Value;

pub(super) const ERROR_TYPES: &[&str] = &[
    "invalid_request_error",
    "authentication_error",
    "permission_error",
    "not_found_error",
    "request_too_large",
    "billing_error",
    "rate_limit_error",
    "insufficient_quota",
    "server_error",
    "service_unavailable_error",
    "overloaded_error",
    "api_error",
    "exceed_context_size_error",
];

pub(super) const ERROR_CODES: &[&str] = &[
    "unsupported_parameter",
    "unknown_parameter",
    "invalid_value",
    "invalid_api_key",
    "model_not_found",
    "context_length_exceeded",
    "exceed_context_size_error",
    "rate_limit_exceeded",
    "insufficient_quota",
    "server_error",
    "server_is_overloaded",
    "slow_down",
    "invalid_encrypted_content",
];

/// Sanitized, bounded remote error labels suitable for `StreamDiagnostic`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct RemoteErrorLabels {
    pub(super) error_type: Option<&'static str>,
    pub(super) error_code: Option<&'static str>,
    pub(super) error_type_sha256: Option<String>,
    pub(super) error_code_sha256: Option<String>,
}

/// Map a raw string label against an allowlist, returning `"unrecognized"` when
/// present but absent from `labels`.
pub(super) fn known_label(value: Option<&str>, labels: &[&'static str]) -> Option<&'static str> {
    value.map(|value| {
        labels
            .iter()
            .copied()
            .find(|label| *label == value)
            .unwrap_or("unrecognized")
    })
}

/// Whether a raw provider error type or code label denotes hard quota / billing exhaustion.
pub(super) fn is_hard_quota_label(raw: &str) -> bool {
    matches!(
        raw,
        "insufficient_quota"
            | "usage_limit_reached"
            | "quota_exceeded"
            | "billing_hard_limit_reached"
            | "credit_balance_too_low"
    )
}

/// Detect `"limit: 0"` or `"limit:0"` (case-insensitive, optional spaces after `:`)
/// when not followed by another digit or fractional decimal digits (so `"limit: 05"`,
/// `"limit:05"`, `"limit: 0.5"`, and `"limit:0.5"` are not matched, while `"limit: 0"`,
/// `"limit:0"`, `"limit: 0."`, and `"limit: 0,"` are).
pub(crate) fn has_zero_limit_phrase(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    let needle = "limit:";
    let mut rest = lower.as_str();
    while let Some(pos) = rest.find(needle) {
        let after_colon = &rest[pos + needle.len()..];
        let trimmed = after_colon.trim_start_matches([' ', '\t']);
        if let Some(after_zero) = trimmed.strip_prefix('0') {
            let bytes = after_zero.as_bytes();
            let followed_by_number = match bytes.first() {
                Some(b) if b.is_ascii_digit() => true,
                Some(b'.') => bytes.get(1).is_some_and(|b| b.is_ascii_digit()),
                _ => false,
            };
            if !followed_by_number {
                return true;
            }
        }
        rest = after_colon;
    }
    false
}

/// Unambiguous billing / hard-quota exhaustion phrases across OpenAI, ChatGPT Codex,
/// Anthropic, OpenRouter, Gemini, and Colab that remain hard quota even on HTTP 400
/// (`invalid_request_error`, e.g. Anthropic's low credit balance refusal).
pub(super) fn is_unambiguous_hard_quota_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("usage limit has been reached")
        || lower.contains("hit your usage limit")
        || lower.contains("usage_limit_reached")
        || lower.contains("exceeded your current quota")
        || lower.contains("credit balance is too low")
        || lower.contains("credit_balance_too_low")
        || lower.contains("insufficient credits")
        || lower.contains("requires more credits")
        || (lower.contains("can only afford")
            && (lower.contains("token")
                || lower.contains("credit")
                || lower.contains("max_tokens")))
        || lower.contains("compute_units_exhausted")
        || lower.contains("spending limit")
        || lower.contains("billing hard limit")
        || lower.contains("billing_hard_limit_reached")
        || lower.contains("free-models-per-day")
        || (lower.contains("free model") && lower.contains("per day"))
        || (lower.contains("rate limit exceeded") && lower.contains("per-day"))
        || lower.contains("daily free limit")
}

/// Recognize hard-quota / billing exhaustion phrases across providers.
///
/// Unambiguous billing/quota phrases match regardless of HTTP status, while
/// `"limit: 0"` is strictly gated on `rate_limited_context` (HTTP 429, rate-limit
/// error labels, or Gemini `RESOURCE_EXHAUSTED`) so HTTP 400 parameter validation
/// messages like `"limit: 0 is invalid"` are never misclassified as hard quota.
pub(super) fn is_hard_quota_error_message(message: &str, rate_limited_context: bool) -> bool {
    is_unambiguous_hard_quota_message(message)
        || (rate_limited_context && has_zero_limit_phrase(message))
}

/// Map a raw provider error type string to a canonical static label.
pub(super) fn classify_error_type_str(raw: Option<&str>) -> Option<&'static str> {
    match raw {
        Some(
            "unavailable_error"
            | "timeout_error"
            | "gateway_timeout"
            | "bad_gateway"
            | "connection_error"
            | "proxy_error",
        ) => Some("service_unavailable_error"),
        Some(s) if is_hard_quota_label(s) => Some("insufficient_quota"),
        other => known_label(other, ERROR_TYPES),
    }
}

/// Map a raw provider error code string to a canonical static label.
pub(super) fn classify_error_code_str(raw: Option<&str>) -> Option<&'static str> {
    match raw {
        Some(s) if is_hard_quota_label(s) => Some("insufficient_quota"),
        other => known_label(other, ERROR_CODES),
    }
}

/// Sanitize an arbitrary JSON field against an allowlist, returning both the
/// bounded static label and a SHA-256 fingerprint when the string is unrecognized.
pub(super) fn sanitize_label(
    value: Option<&Value>,
    allowlist: &[&'static str],
) -> (Option<&'static str>, Option<String>) {
    match value {
        None | Some(Value::Null) => (None, None),
        Some(Value::String(s)) => match allowlist.iter().copied().find(|label| *label == s.as_str()) {
            Some(label) => (Some(label), None),
            None => (Some("unrecognized"), Some(digest(s.as_bytes()))),
        },
        Some(_) => (Some("non_string"), None),
    }
}

/// Sanitize a JSON error `type` value, including alias normalization.
pub(super) fn sanitize_error_type(
    value: Option<&Value>,
) -> (Option<&'static str>, Option<String>) {
    match value {
        Some(Value::String(s))
            if matches!(
                s.as_str(),
                "unavailable_error"
                    | "timeout_error"
                    | "gateway_timeout"
                    | "bad_gateway"
                    | "connection_error"
                    | "proxy_error"
            ) =>
        {
            (Some("service_unavailable_error"), None)
        }
        Some(Value::String(s)) if is_hard_quota_label(s.as_str()) => {
            (Some("insufficient_quota"), None)
        }
        other => sanitize_label(other, ERROR_TYPES),
    }
}

/// Sanitize a JSON error `code` value, including hard-quota alias normalization.
pub(super) fn sanitize_error_code(
    value: Option<&Value>,
) -> (Option<&'static str>, Option<String>) {
    match value {
        Some(Value::String(s)) if is_hard_quota_label(s.as_str()) => {
            (Some("insufficient_quota"), None)
        }
        other => sanitize_label(other, ERROR_CODES),
    }
}

/// Map an integer HTTP status code embedded in a gateway error payload
/// (e.g. OpenRouter or local OpenAI-compatible servers) to its canonical
/// `(error_type, default_error_code)` pair.
pub(super) fn classify_http_status(code: u64) -> Option<(&'static str, Option<&'static str>)> {
    match code {
        400 | 422 => Some(("invalid_request_error", None)),
        401 => Some(("authentication_error", None)),
        402 => Some(("billing_error", Some("insufficient_quota"))),
        403 => Some(("permission_error", None)),
        404 => Some(("not_found_error", None)),
        408 | 502 | 503 | 504 | 520..=530 => Some(("service_unavailable_error", None)),
        413 => Some(("request_too_large", None)),
        429 => Some(("rate_limit_error", Some("rate_limit_exceeded"))),
        500..=599 => Some(("server_error", None)),
        _ => None,
    }
}

/// Recognize provider error messages indicating prompt/context-window overflow
/// across OpenAI, Anthropic, Gemini, OpenRouter, and local LLM servers.
pub(super) fn is_context_length_overflow_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("prompt is too long")
        || lower.contains("maximum context length")
        || lower.contains("context_length_exceeded")
        || lower.contains("context length exceeded")
        || lower.contains("exceeds the available context size")
        || lower.contains("exceed_context_size_error")
        || lower.contains("exceeds the model's maximum context")
        || lower.contains("exceeds the maximum number of tokens")
        || lower.contains("maximum model length")
        || lower.contains("max_model_len")
        || (lower.contains("input token count") && lower.contains("exceed"))
        || (lower.contains("context window") && lower.contains("exceed"))
        || (lower.contains("token limit") && lower.contains("exceed"))
        || (lower.contains("max_tokens must be at least 1") && lower.contains("got "))
        || lower.contains("input is too long")
}

/// Whether the classified error labels or message indicate a context-length overflow.
pub(super) fn is_context_length_overflow(
    error_type: Option<&str>,
    error_code: Option<&str>,
    message: Option<&str>,
) -> bool {
    error_type == Some("exceed_context_size_error")
        || error_code == Some("exceed_context_size_error")
        || error_code == Some("context_length_exceeded")
        || message.is_some_and(is_context_length_overflow_message)
}

/// Classify a streaming provider error payload (`type`, `code`, `message`) into
/// sanitized, bounded `RemoteErrorLabels`.
pub(super) fn classify_remote_error(
    error_type: Option<&Value>,
    error_code: Option<&Value>,
    message: Option<&str>,
) -> RemoteErrorLabels {
    let (mut remote_type, mut remote_type_sha256) = sanitize_error_type(error_type);
    let (mut remote_code, mut remote_code_sha256) =
        if let Some(num) = error_code.and_then(Value::as_u64) {
            if let Some((mapped_type, mapped_code)) = classify_http_status(num) {
                if remote_type.is_none() {
                    remote_type = Some(mapped_type);
                    remote_type_sha256 = None;
                }
                (mapped_code, None)
            } else {
                (Some("unrecognized"), Some(digest(num.to_string().as_bytes())))
            }
        } else {
            sanitize_error_code(error_code)
        };

    if is_context_length_overflow(remote_type, remote_code, message) {
        if remote_type.is_none() {
            remote_type = Some("invalid_request_error");
            remote_type_sha256 = None;
        }
        remote_code = Some("context_length_exceeded");
        remote_code_sha256 = None;
    }

    let is_rate_limited_context = remote_type == Some("rate_limit_error")
        || remote_code == Some("rate_limit_exceeded")
        || error_code.and_then(Value::as_u64) == Some(429)
        || error_type.and_then(Value::as_str) == Some("RESOURCE_EXHAUSTED");

    if remote_code != Some("context_length_exceeded")
        && (remote_type == Some("insufficient_quota")
            || remote_type == Some("billing_error")
            || remote_code == Some("insufficient_quota")
            || message.is_some_and(|m| is_hard_quota_error_message(m, is_rate_limited_context)))
    {
        if remote_type != Some("billing_error") {
            remote_type = Some("insufficient_quota");
        }
        remote_code = Some("insufficient_quota");
        remote_type_sha256 = None;
        remote_code_sha256 = None;
    }

    RemoteErrorLabels {
        error_type: remote_type,
        error_code: remote_code,
        error_type_sha256: remote_type_sha256,
        error_code_sha256: remote_code_sha256,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn zero_limit_phrase_rejects_multi_digit_and_decimal_numbers() {
        assert!(has_zero_limit_phrase("Quota exceeded, limit: 0"));
        assert!(has_zero_limit_phrase("Quota exceeded, limit:0"));
        assert!(has_zero_limit_phrase("Quota exceeded, limit:   0, retry later"));
        assert!(has_zero_limit_phrase("Quota exceeded, LIMIT: 0."));
        assert!(has_zero_limit_phrase(
            "Quota exceeded for metric: free_tier_requests, limit: 0, please upgrade"
        ));
        assert!(has_zero_limit_phrase(
            "burst limit: 0.5, daily limit: 0"
        ));
        assert!(!has_zero_limit_phrase("Quota exceeded, limit: 05"));
        assert!(!has_zero_limit_phrase("Quota exceeded, limit:05"));
        assert!(!has_zero_limit_phrase("Rate limit reached, limit: 0.5 req/s"));
        assert!(!has_zero_limit_phrase("Rate limit reached, limit:0.5 req/s"));
        assert!(!has_zero_limit_phrase("Quota exceeded, limit: 00"));
    }

    #[test]
    fn hard_quota_gating_splits_unambiguous_billing_from_limit_zero() {
        for msg in [
            "Your credit balance is too low to access the Anthropic API.",
            "The usage limit has been reached.",
            "You exceeded your current quota, please check billing.",
            "Billing hard limit reached.",
            "Insufficient credits.",
            "This request requires more credits, or fewer max_tokens. You requested up to 16384 tokens, but can only afford 2666.",
            "Organization spending limit reached.",
            "Daily free limit reached.",
        ] {
            assert!(
                is_hard_quota_error_message(msg, false),
                "unambiguous message must match without rate-limit context: {msg}"
            );
            assert!(
                is_hard_quota_error_message(msg, true),
                "unambiguous message must match with rate-limit context: {msg}"
            );
        }

        assert!(
            !is_hard_quota_error_message("We can only afford one attempt", false),
            "non-billing 'can only afford' text must not match hard quota without rate-limit context"
        );
        assert!(
            !is_hard_quota_error_message("We can only afford one attempt", true),
            "non-billing 'can only afford' text must not match hard quota with rate-limit context"
        );

        assert!(
            !is_hard_quota_error_message("limit: 0 is invalid", false),
            "HTTP 400 validation message must not match hard quota"
        );
        assert!(
            is_hard_quota_error_message("Quota exceeded for metric: free_tier, limit: 0", true),
            "rate-limited zero-limit quota error must match hard quota"
        );
        assert!(
            !is_hard_quota_error_message("Quota exceeded for metric: rpm, limit: 05", true),
            "limit: 05 must not match zero-limit hard quota"
        );
        assert!(
            !is_hard_quota_error_message("Quota exceeded for metric: rpm, limit: 0.5", true),
            "limit: 0.5 must not match zero-limit hard quota"
        );
    }

    #[test]
    fn classify_remote_error_handles_anthropic_400_credit_balance_and_limit_zero_gating() {
        let anthropic_credit = classify_remote_error(
            Some(&json!("invalid_request_error")),
            None,
            Some("Your credit balance is too low to access the Anthropic API."),
        );
        assert_eq!(anthropic_credit.error_type, Some("insufficient_quota"));
        assert_eq!(anthropic_credit.error_code, Some("insufficient_quota"));

        let validation_limit_zero = classify_remote_error(
            Some(&json!("invalid_request_error")),
            Some(&json!(400)),
            Some("limit: 0 is invalid"),
        );
        assert_eq!(validation_limit_zero.error_type, Some("invalid_request_error"));
        assert_eq!(validation_limit_zero.error_code, None);

        let untyped_limit_zero = classify_remote_error(None, None, Some("limit: 0 is invalid"));
        assert_ne!(untyped_limit_zero.error_type, Some("insufficient_quota"));
        assert_ne!(untyped_limit_zero.error_code, Some("insufficient_quota"));

        let rate_limited_zero = classify_remote_error(
            Some(&json!("rate_limit_error")),
            Some(&json!(429)),
            Some("Quota exceeded for metric: free_tier_requests, limit: 0"),
        );
        assert_eq!(rate_limited_zero.error_type, Some("insufficient_quota"));
        assert_eq!(rate_limited_zero.error_code, Some("insufficient_quota"));

        let rate_limited_decimal = classify_remote_error(
            Some(&json!("rate_limit_error")),
            Some(&json!(429)),
            Some("Rate limit reached, limit: 0.5 req/s"),
        );
        assert_eq!(rate_limited_decimal.error_type, Some("rate_limit_error"));
        assert_eq!(rate_limited_decimal.error_code, Some("rate_limit_exceeded"));

        let billing_no_code = classify_remote_error(
            Some(&json!("billing_error")),
            None,
            Some("Account billing hold."),
        );
        assert_eq!(billing_no_code.error_type, Some("billing_error"));
        assert_eq!(billing_no_code.error_code, Some("insufficient_quota"));
    }

    #[test]
    fn context_length_overflow_detects_gemini_and_prevents_billing_overwrite() {
        let gemini_overflow = classify_remote_error(
            Some(&json!("INVALID_ARGUMENT")),
            Some(&json!(400)),
            Some("The input token count (1500000) exceeds the maximum number of tokens allowed (1048576)."),
        );
        assert_eq!(gemini_overflow.error_code, Some("context_length_exceeded"));

        // Even if billing_error type or billing phrase co-occurs with context overflow,
        // context_length_exceeded must not be overwritten by insufficient_quota.
        let billing_with_overflow = classify_remote_error(
            Some(&json!("billing_error")),
            None,
            Some("The input token count (200000) exceeds the maximum number of tokens allowed (128000)."),
        );
        assert_eq!(
            billing_with_overflow.error_code,
            Some("context_length_exceeded")
        );
    }
}
