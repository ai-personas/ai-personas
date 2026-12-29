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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_in_seconds: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_delay_secs: Option<u64>,
}

impl Diagnostic {
    /// Whether `message` indicates hard quota or billing exhaustion.
    ///
    /// Unambiguous billing/quota phrases match regardless of HTTP status, while
    /// `"limit: 0"` is strictly gated on `rate_limited_context` (HTTP 429,
    /// rate-limit error labels, or Gemini `RESOURCE_EXHAUSTED`).
    pub(crate) fn is_hard_quota_message(message: &str, rate_limited_context: bool) -> bool {
        error_classify::is_hard_quota_error_message(message, rate_limited_context)
    }

    /// Whether `message` contains a zero-limit phrase (`"limit: 0"` / `"limit:0"`),
    /// rejecting fractional or multi-digit values such as `"limit: 0.5"` or `"limit: 05"`.
    pub(crate) fn has_zero_limit_phrase(message: &str) -> bool {
        error_classify::has_zero_limit_phrase(message)
    }
}

const MAX_CAPTURE_BYTES: usize = 256 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_DIAGNOSTIC_MESSAGE_BYTES: usize = 4 * 1024;
const MIN_RESETS_AT_UNIX: u64 = 1_000_000_000; // 2001-09-09T01:46:40Z
const MAX_RESETS_AT_UNIX: u64 = 4_102_444_800; // 2100-01-01T00:00:00Z
const MAX_RESETS_IN_SECONDS: u64 = 365 * 86_400; // 1 year
const MAX_RETRY_AFTER_MS: u64 = MAX_RESETS_IN_SECONDS * 1000;
const EPOCH_MS_THRESHOLD: u64 = 1_000_000_000_000;

fn truncate_utf8_message(message: &mut String, max_bytes: usize) {
    if message.len() <= max_bytes {
        return;
    }
    const SUFFIX: &str = "... [truncated]";
    let budget = max_bytes.saturating_sub(SUFFIX.len());
    let mut cut = budget.min(message.len());
    while cut > 0 && !message.is_char_boundary(cut) {
        cut -= 1;
    }
    message.truncate(cut);
    message.push_str(SUFFIX);
}

fn extract_bounded_u64(val: Option<&Value>, min: u64, max: u64) -> Option<u64> {
    let raw = val?;
    let n = raw.as_u64().or_else(|| {
        raw.as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|s| s.parse::<u64>().ok())
    })?;
    (n >= min && n <= max).then_some(n)
}

fn extract_unix_timestamp(val: Option<&Value>) -> Option<u64> {
    let raw = val?;
    if let Some(s) = raw.as_str() {
        let trimmed = s.trim();
        if let Some(ts) = super::parse_rfc3339_unix(trimmed)
            .or_else(|| super::parse_imf_fixdate_unix(trimmed))
            .and_then(|ts| u64::try_from(ts).ok())
        {
            return (MIN_RESETS_AT_UNIX..=MAX_RESETS_AT_UNIX)
                .contains(&ts)
                .then_some(ts);
        }
    }
    let n = raw.as_u64().or_else(|| {
        raw.as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|s| s.parse::<u64>().ok())
    })?;
    let secs = if n >= EPOCH_MS_THRESHOLD { n / 1000 } else { n };
    (MIN_RESETS_AT_UNIX..=MAX_RESETS_AT_UNIX)
        .contains(&secs)
        .then_some(secs)
}

fn parse_duration_prefix_ms(input: &str, require_entire: bool) -> Option<u64> {
    let trimmed = if require_entire {
        input.trim()
    } else {
        input.trim_start()
    };
    if trimmed.is_empty() || (require_entire && trimmed.len() > 64) {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut idx = 0usize;
    let mut total_ms = 0.0_f64;
    let mut saw_part = false;
    while idx < bytes.len() && idx < 64 {
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx >= bytes.len() {
            break;
        }
        let num_start = idx;
        let mut saw_dot = false;
        let mut saw_digit = false;
        while idx < bytes.len() {
            let b = bytes[idx];
            if b.is_ascii_digit() {
                saw_digit = true;
                idx += 1;
            } else if b == b'.' && !saw_dot {
                saw_dot = true;
                idx += 1;
            } else {
                break;
            }
        }
        if !saw_digit {
            if require_entire {
                return None;
            }
            break;
        }
        let Ok(num) = trimmed[num_start..idx].parse::<f64>() else {
            if require_entire {
                return None;
            }
            break;
        };
        if !num.is_finite() || num < 0.0 {
            if require_entire {
                return None;
            }
            break;
        }
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        let unit_start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_alphabetic() {
            idx += 1;
        }
        let unit = trimmed[unit_start..idx].to_ascii_lowercase();
        let part_ms = match unit.as_str() {
            "ms" | "msec" | "msecs" | "millisecond" | "milliseconds" => num,
            "s" | "sec" | "secs" | "second" | "seconds" => num * 1000.0,
            "m" | "min" | "mins" | "minute" | "minutes" => num * 60_000.0,
            "h" | "hr" | "hrs" | "hour" | "hours" => num * 3_600_000.0,
            "d" | "day" | "days" => num * 86_400_000.0,
            _ => {
                if require_entire {
                    return None;
                }
                break;
            }
        };
        total_ms += part_ms;
        saw_part = true;
    }
    if !saw_part || !total_ms.is_finite() || total_ms < 0.0 {
        return None;
    }
    let rounded_ms = total_ms.ceil().min(u64::MAX as f64) as u64;
    (rounded_ms <= MAX_RETRY_AFTER_MS).then_some(rounded_ms)
}

fn ms_to_ceil_secs(ms: u64) -> Option<u64> {
    let secs = if ms == 0 {
        0
    } else {
        ms.saturating_add(999) / 1000
    };
    (secs <= MAX_RESETS_IN_SECONDS).then_some(secs)
}

fn parse_duration_string_secs(raw: &str) -> Option<u64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return None;
    }
    if let Ok(secs) = trimmed.parse::<u64>() {
        return (secs <= MAX_RESETS_IN_SECONDS).then_some(secs);
    }
    if let Ok(secs) = trimmed.parse::<f64>() {
        if secs.is_finite() && secs >= 0.0 {
            let rounded = secs.ceil().min(u64::MAX as f64) as u64;
            return (rounded <= MAX_RESETS_IN_SECONDS).then_some(rounded);
        }
    }
    let ms = parse_duration_prefix_ms(trimmed, true)?;
    ms_to_ceil_secs(ms)
}

fn extract_retry_delay_value(val: Option<&Value>) -> Option<u64> {
    let raw = val?;
    if let Some(secs) = raw.as_u64() {
        return (secs <= MAX_RESETS_IN_SECONDS).then_some(secs);
    }
    if let Some(secs) = raw.as_f64() {
        if secs.is_finite() && secs >= 0.0 {
            let rounded = secs.ceil().min(u64::MAX as f64) as u64;
            return (rounded <= MAX_RESETS_IN_SECONDS).then_some(rounded);
        }
    }
    raw.as_str().and_then(parse_duration_string_secs)
}

fn extract_retry_after_ms_value(val: Option<&Value>, default_unit_is_secs: bool) -> Option<u64> {
    let raw = val?;
    if let Some(n) = raw.as_u64() {
        let ms = if default_unit_is_secs {
            n.checked_mul(1000)?
        } else {
            n
        };
        return (ms <= MAX_RETRY_AFTER_MS).then_some(ms);
    }
    if let Some(f) = raw.as_f64() {
        if f.is_finite() && f >= 0.0 {
            let scaled = if default_unit_is_secs { f * 1000.0 } else { f };
            let ms = scaled.ceil().min(u64::MAX as f64) as u64;
            return (ms <= MAX_RETRY_AFTER_MS).then_some(ms);
        }
    }
    let s = raw.as_str()?.trim();
    if s.is_empty() || s.len() > 64 {
        return None;
    }
    if let Ok(n) = s.parse::<u64>() {
        let ms = if default_unit_is_secs {
            n.checked_mul(1000)?
        } else {
            n
        };
        return (ms <= MAX_RETRY_AFTER_MS).then_some(ms);
    }
    if let Ok(f) = s.parse::<f64>() {
        if f.is_finite() && f >= 0.0 {
            let scaled = if default_unit_is_secs { f * 1000.0 } else { f };
            let ms = scaled.ceil().min(u64::MAX as f64) as u64;
            return (ms <= MAX_RETRY_AFTER_MS).then_some(ms);
        }
    }
    parse_duration_prefix_ms(s, true)
}

fn extract_retry_after_ms_from_obj(obj: &Value) -> Option<u64> {
    extract_retry_after_ms_value(obj.get("retryAfterMs"), false)
        .or_else(|| extract_retry_after_ms_value(obj.get("retry_after_ms"), false))
        .or_else(|| extract_retry_after_ms_value(obj.get("retry_after"), true))
        .or_else(|| extract_retry_after_ms_value(obj.get("retryAfter"), true))
}

fn extract_retry_delay_from_obj(obj: &Value) -> Option<u64> {
    extract_retry_delay_value(obj.get("retryDelay"))
        .or_else(|| extract_retry_delay_value(obj.get("retry_delay")))
}

fn extract_resets_at_from_obj(obj: &Value) -> Option<u64> {
    extract_unix_timestamp(obj.get("resets_at"))
        .or_else(|| extract_unix_timestamp(obj.get("reset_at")))
}

fn lookup_header_ci<'a>(headers: &'a Value, name: &str) -> Option<&'a Value> {
    headers
        .as_object()?
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v)
}

fn extract_natural_language_retry_delay_secs(message: &str) -> Option<u64> {
    let lower = message.to_ascii_lowercase();
    for phrase in [
        "retry in ",
        "retry after ",
        "try again in ",
        "try again after ",
    ] {
        let mut search_from = 0usize;
        while let Some(rel) = lower[search_from..].find(phrase) {
            let after = search_from + rel + phrase.len();
            if let Some(ms) = parse_duration_prefix_ms(&lower[after..], false) {
                if let Some(secs) = ms_to_ceil_secs(ms) {
                    return Some(secs);
                }
            }
            search_from = after;
        }
    }
    None
}

pub(super) struct Capture {
    bytes: Vec<u8>,
    observed: usize,
    truncated: bool,
    hash: Sha256,
    secrets: Vec<Secret>,
    private_input: bool,
}

impl Capture {
    pub fn new(secrets: impl Into<Vec<Secret>>, private_input: bool) -> Self {
        Self {
            bytes: Vec::new(),
            observed: 0,
            truncated: false,
            hash: Sha256::new(),
            secrets: secrets.into(),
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

    #[allow(dead_code)]
    pub fn diagnostic(&self, complete: bool, is_colab: bool) -> Diagnostic {
        self.diagnostic_with_status(complete, is_colab, None)
    }

    pub fn diagnostic_with_status(
        &self,
        complete: bool,
        is_colab: bool,
        http_status: Option<u16>,
    ) -> Diagnostic {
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
            resets_at_unix: None,
            resets_in_seconds: None,
            retry_after_ms: None,
            retry_delay_secs: None,
        };
        if !complete { return result; }
        let Ok(value) = serde_json::from_slice::<Value>(&self.bytes) else { return result; };
        result.json_observed = true;
        // Gemini streaming/REST endpoints sometimes return JSON array error bodies like
        // `[{"error": {...}}]`. Unwrap the first element before inspecting error fields.
        let root = value.as_array().and_then(|a| a.first()).unwrap_or(&value);
        // Responses standalone error events can use flat code/message fields;
        // HTTP and streaming routes use nested `error` or `response.error`.
        let error = root
            .get("error")
            .filter(|error| error.is_object())
            .or_else(|| {
                root.get("response")
                    .and_then(|r| r.get("error"))
                    .filter(|error| error.is_object())
            })
            .unwrap_or(root);
        // OpenRouter often wraps the upstream provider error JSON string inside `error.metadata.raw`.
        let metadata_raw_str = error
            .get("metadata")
            .and_then(|m| m.get("raw"))
            .and_then(Value::as_str);
        let metadata_raw_val = metadata_raw_str
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
        let raw_error = metadata_raw_val.as_ref().map(|v| {
            let v_root = v.as_array().and_then(|a| a.first()).unwrap_or(v);
            v_root
                .get("error")
                .filter(|e| e.is_object())
                .unwrap_or(v_root)
        });

        let metadata_obj = error.get("metadata").filter(|m| m.is_object());
        let metadata_headers = metadata_obj
            .and_then(|m| m.get("headers"))
            .filter(|h| h.is_object());
        let raw_metadata_headers = raw_error
            .and_then(|e| e.get("metadata"))
            .and_then(|m| m.get("headers"))
            .filter(|h| h.is_object());

        let extract_header_reset_ts = |headers: &Value| -> Option<u64> {
            [
                "x-ratelimit-reset",
                "anthropic-ratelimit-requests-reset",
                "anthropic-ratelimit-tokens-reset",
                "anthropic-ratelimit-input-tokens-reset",
                "anthropic-ratelimit-output-tokens-reset",
            ]
            .into_iter()
            .find_map(|name| extract_unix_timestamp(lookup_header_ci(headers, name)))
        };

        result.resets_at_unix = extract_resets_at_from_obj(error)
            .or_else(|| extract_resets_at_from_obj(root))
            .or_else(|| metadata_obj.and_then(extract_resets_at_from_obj))
            .or_else(|| raw_error.and_then(extract_resets_at_from_obj))
            .or_else(|| metadata_headers.and_then(extract_header_reset_ts))
            .or_else(|| raw_metadata_headers.and_then(extract_header_reset_ts));

        let extract_relative_reset_secs = |headers: &Value| -> Option<u64> {
            let val = lookup_header_ci(headers, "x-ratelimit-reset")?;
            if extract_unix_timestamp(Some(val)).is_some() {
                return None;
            }
            extract_bounded_u64(Some(val), 1, MAX_RESETS_IN_SECONDS).or_else(|| {
                val.as_str()
                    .and_then(parse_duration_string_secs)
                    .filter(|&secs| secs > 0 && secs < MIN_RESETS_AT_UNIX)
            })
        };
        let header_relative_reset = metadata_headers
            .and_then(extract_relative_reset_secs)
            .or_else(|| raw_metadata_headers.and_then(extract_relative_reset_secs));

        result.resets_in_seconds =
            extract_bounded_u64(error.get("resets_in_seconds"), 0, MAX_RESETS_IN_SECONDS)
                .or_else(|| {
                    extract_bounded_u64(root.get("resets_in_seconds"), 0, MAX_RESETS_IN_SECONDS)
                })
                .or_else(|| {
                    raw_error.and_then(|e| {
                        extract_bounded_u64(e.get("resets_in_seconds"), 0, MAX_RESETS_IN_SECONDS)
                    })
                })
                .or(header_relative_reset);

        let details_retry_delay = |obj: &Value| -> Option<u64> {
            obj.get("details")
                .and_then(Value::as_array)?
                .iter()
                .find_map(extract_retry_delay_from_obj)
        };
        let details_retry_after_ms = |obj: &Value| -> Option<u64> {
            obj.get("details")
                .and_then(Value::as_array)?
                .iter()
                .find_map(extract_retry_after_ms_from_obj)
        };

        result.retry_delay_secs = details_retry_delay(error)
            .or_else(|| extract_retry_delay_from_obj(error))
            .or_else(|| extract_retry_delay_from_obj(root))
            .or_else(|| raw_error.and_then(details_retry_delay))
            .or_else(|| raw_error.and_then(extract_retry_delay_from_obj));

        result.retry_after_ms = extract_retry_after_ms_from_obj(error)
            .or_else(|| error.get("data").and_then(extract_retry_after_ms_from_obj))
            .or_else(|| extract_retry_after_ms_from_obj(root))
            .or_else(|| root.get("data").and_then(extract_retry_after_ms_from_obj))
            .or_else(|| metadata_obj.and_then(extract_retry_after_ms_from_obj))
            .or_else(|| raw_error.and_then(extract_retry_after_ms_from_obj))
            .or_else(|| {
                raw_error
                    .and_then(|e| e.get("data"))
                    .and_then(extract_retry_after_ms_from_obj)
            })
            .or_else(|| details_retry_after_ms(error))
            .or_else(|| raw_error.and_then(details_retry_after_ms));

        for hdrs in [metadata_headers, raw_metadata_headers].into_iter().flatten() {
            if result.retry_after_ms.is_none() {
                result.retry_after_ms =
                    extract_retry_after_ms_value(lookup_header_ci(hdrs, "retry-after-ms"), false);
            }
            if let Some(ra_val) = lookup_header_ci(hdrs, "retry-after") {
                if result.retry_delay_secs.is_none() {
                    if let Some(secs) = extract_retry_delay_value(Some(ra_val)) {
                        result.retry_delay_secs = Some(secs);
                    }
                }
                if result.resets_at_unix.is_none() {
                    if let Some(ts) = ra_val
                        .as_str()
                        .and_then(|s| {
                            super::parse_imf_fixdate_unix(s)
                                .or_else(|| super::parse_rfc3339_unix(s))
                        })
                        .and_then(|ts| u64::try_from(ts).ok())
                        .filter(|&ts| (MIN_RESETS_AT_UNIX..=MAX_RESETS_AT_UNIX).contains(&ts))
                    {
                        result.resets_at_unix = Some(ts);
                    }
                }
            }
        }

        let primary_msg = error["message"]
            .as_str()
            .or_else(|| root["detail"].as_str())
            .or_else(|| root["error"].as_str());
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
                truncate_utf8_message(&mut message, MAX_DIAGNOSTIC_MESSAGE_BYTES);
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
            root["detail"].as_str(),
            root["error"].as_str(),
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

        // Across all providers, normalize unambiguous billing/quota exhaustion messages
        // (including Anthropic HTTP 400 `invalid_request_error` credit-balance refusals,
        // even when `private_input == true` withholds the rendered message), hard-quota
        // type/code labels, HTTP 402 billing errors, and rate-limited/429/`RESOURCE_EXHAUSTED`
        // zero-limit or Gemini billing payloads to canonical `insufficient_quota`.
        let raw_hard_quota_label = raw_type_str.is_some_and(error_classify::is_hard_quota_label)
            || raw_code_str.is_some_and(error_classify::is_hard_quota_label);
        let is_resource_exhausted = error["status"].as_str() == Some("RESOURCE_EXHAUSTED")
            || raw_error.and_then(|e| e["status"].as_str()) == Some("RESOURCE_EXHAUSTED");
        let is_rate_limited_or_429 = http_status == Some(429)
            || int_code == Some(429)
            || result.error_type == Some("rate_limit_error")
            || result.error_code == Some("rate_limit_exceeded")
            || is_resource_exhausted;
        if is_rate_limited_or_429
            && result.resets_at_unix.is_none()
            && result.resets_in_seconds.is_none()
            && result.retry_after_ms.is_none()
            && result.retry_delay_secs.is_none()
        {
            result.retry_delay_secs = all_messages
                .iter()
                .copied()
                .find_map(extract_natural_language_retry_delay_secs);
        }
        let is_billing_402 = http_status == Some(402) || int_code == Some(402);
        let gemini_billing_exhausted = is_resource_exhausted
            && all_messages
                .iter()
                .any(|m| m.to_ascii_lowercase().contains("billing"));
        let is_billing_exhaustion = is_billing_402
            || result.error_type == Some("billing_error")
            || matches!(
                raw_type_str,
                Some("billing_error" | "credit_balance_too_low" | "billing_hard_limit_reached")
            )
            || matches!(
                raw_code_str,
                Some("billing_error" | "credit_balance_too_low" | "billing_hard_limit_reached")
            )
            || gemini_billing_exhausted
            || all_messages
                .iter()
                .copied()
                .any(|m| crate::fabric::is_billing_exhaustion_error(http_status, Some(m)));
        let hard_quota_msg = all_messages
            .iter()
            .copied()
            .any(|m| error_classify::is_hard_quota_error_message(m, is_rate_limited_or_429))
            || gemini_billing_exhausted;
        if result.error_code != Some("context_length_exceeded")
            && (raw_hard_quota_label
                || result.error_type == Some("insufficient_quota")
                || result.error_code == Some("insufficient_quota")
                || is_billing_exhaustion
                || hard_quota_msg)
        {
            result.error_code = Some("insufficient_quota");
            result.error_type = if is_billing_exhaustion {
                Some("billing_error")
            } else {
                Some("insufficient_quota")
            };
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
            if let Some(rest) = message
                .strip_prefix("Unsupported parameter: ")
                .or_else(|| message.strip_prefix("Unknown parameter: "))
                .or_else(|| message.strip_prefix("Unrecognized request argument supplied: "))
            {
                let without_dot = rest.strip_suffix('.').unwrap_or(rest);
                let candidate = without_dot
                    .strip_prefix('\'')
                    .and_then(|s| s.strip_suffix('\''))
                    .unwrap_or(without_dot);
                if let Some(&parameter) = PARAMETERS.iter().find(|&&p| p == candidate) {
                    result.unsupported_parameter = Some(parameter);
                }
            } else if let Some(candidate) = message.strip_suffix(" is not supported on this model")
            {
                if let Some(&parameter) = PARAMETERS.iter().find(|&&p| p == candidate) {
                    result.unsupported_parameter = Some(parameter);
                }
            }
        }
        result
    }
}

pub(super) fn is_context_length_exceeded_message(message: &str) -> bool {
    error_classify::is_context_length_overflow_message(message)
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

#[cfg(test)]
mod tests {
    use super::super::Secret;
    use super::*;
    use serde_json::{json, Value};

    fn capture_diag(body: &Value, http_status: Option<u16>) -> Diagnostic {
        let mut capture = Capture::new(
            [Secret::new("dummy".into()), Secret::new("dummy".into())],
            false,
        );
        let bytes = serde_json::to_vec(body).unwrap();
        assert!(capture.push(&bytes));
        capture.diagnostic_with_status(true, false, http_status)
    }

    #[test]
    fn chatgpt_usage_limit_reached_429_normalizes_to_insufficient_quota_with_resets() {
        let diag = capture_diag(
            &json!({
                "error": {
                    "type": "usage_limit_reached",
                    "message": "The usage limit has been reached",
                    "plan_type": "plus",
                    "resets_at": 1_766_670_000u64,
                    "resets_in_seconds": 14_400u64
                }
            }),
            Some(429),
        );
        assert_eq!(diag.error_type, Some("insufficient_quota"));
        assert_eq!(diag.error_code, Some("insufficient_quota"));
        assert_eq!(diag.resets_at_unix, Some(1_766_670_000));
        assert_eq!(diag.resets_in_seconds, Some(14_400));
        let serialized = serde_json::to_value(&diag).unwrap();
        assert_eq!(serialized["resets_at_unix"], 1_766_670_000u64);
        assert_eq!(serialized["resets_in_seconds"], 14_400u64);

        // Flat top-level detail + resets_at with HTTP 429 also normalizes cleanly.
        let flat = capture_diag(
            &json!({
                "detail": "You have hit your usage limit. Try again later.",
                "resets_at": 1_766_675_000u64,
                "resets_in_seconds": 3_600u64
            }),
            Some(429),
        );
        assert_eq!(flat.error_type, Some("insufficient_quota"));
        assert_eq!(flat.error_code, Some("insufficient_quota"));
        assert_eq!(flat.resets_at_unix, Some(1_766_675_000));
        assert_eq!(flat.resets_in_seconds, Some(3_600));
    }

    #[test]
    fn transient_429_stays_rate_limit_and_out_of_bounds_resets_ignored() {
        let transient = capture_diag(
            &json!({
                "error": {
                    "type": "rate_limit_error",
                    "code": "rate_limit_exceeded",
                    "message": "Rate limit reached on RPM. Retry in 5s.",
                    "resets_at": 99_999_999_999_999u64,
                    "resets_in_seconds": 999_999_999u64
                }
            }),
            Some(429),
        );
        assert_eq!(transient.error_type, Some("rate_limit_error"));
        assert_eq!(transient.error_code, Some("rate_limit_exceeded"));
        assert_eq!(transient.resets_at_unix, None);
        assert_eq!(transient.resets_in_seconds, None);
        let serialized = serde_json::to_value(&transient).unwrap();
        assert!(serialized.get("resets_at_unix").is_none());
        assert!(serialized.get("resets_in_seconds").is_none());
    }

    #[test]
    fn hard_quota_aliases_and_402_normalize_across_providers() {
        for (label, expected_type) in [
            ("usage_limit_reached", "insufficient_quota"),
            ("quota_exceeded", "insufficient_quota"),
            ("billing_hard_limit_reached", "billing_error"),
            ("credit_balance_too_low", "billing_error"),
            ("billing_error", "billing_error"),
        ] {
            let by_type = capture_diag(
                &json!({"error": {"type": label, "message": "Quota error"}}),
                Some(429),
            );
            assert_eq!(by_type.error_type, Some(expected_type), "type={label}");
            assert_eq!(by_type.error_code, Some("insufficient_quota"), "type={label}");

            let by_code = capture_diag(
                &json!({"error": {"code": label, "message": "Quota error"}}),
                Some(429),
            );
            assert_eq!(by_code.error_type, Some(expected_type), "code={label}");
            assert_eq!(by_code.error_code, Some("insufficient_quota"), "code={label}");
        }

        let http_402 = capture_diag(
            &json!({"error": {"message": "Insufficient credits"}}),
            Some(402),
        );
        assert_eq!(http_402.error_type, Some("billing_error"));
        assert_eq!(http_402.error_code, Some("insufficient_quota"));

        for (phrase, expected_type) in [
            ("The usage limit has been reached", "insufficient_quota"),
            ("You hit your usage limit for today", "insufficient_quota"),
            ("You exceeded your current quota, please check billing.", "insufficient_quota"),
            ("Quota exceeded for metric: free_tier_requests, limit: 0", "insufficient_quota"),
            ("Your credit balance is too low to access the API.", "billing_error"),
            ("Organization spending limit reached", "billing_error"),
            ("Reached billing hard limit for this account", "billing_error"),
            ("Rate limit exceeded: free-models-per-day.", "insufficient_quota"),
            ("Daily free limit reached.", "insufficient_quota"),
        ] {
            let by_phrase = capture_diag(
                &json!({"error": {"type": "rate_limit_error", "message": phrase}}),
                Some(429),
            );
            assert_eq!(
                by_phrase.error_type,
                Some(expected_type),
                "phrase={phrase}"
            );
            assert_eq!(
                by_phrase.error_code,
                Some("insufficient_quota"),
                "phrase={phrase}"
            );
        }
    }

    #[test]
    fn anthropic_http_400_credit_balance_normalizes_even_with_private_input() {
        let mut capture = Capture::new(
            [Secret::new("dummy".into()), Secret::new("dummy".into())],
            true,
        );
        let body = json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "message": "Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits."
            }
        });
        let bytes = serde_json::to_vec(&body).unwrap();
        assert!(capture.push(&bytes));
        let diag = capture.diagnostic_with_status(true, false, Some(400));
        assert_eq!(diag.error_type, Some("billing_error"));
        assert_eq!(diag.error_code, Some("insufficient_quota"));
        assert!(diag.message_redacted);
        assert_eq!(
            diag.message.as_deref(),
            Some("[Provider explanation withheld for a request containing private continuation items]")
        );
    }

    #[test]
    fn http_400_limit_zero_validation_is_not_classified_as_hard_quota() {
        let validation = capture_diag(
            &json!({
                "error": {
                    "type": "invalid_request_error",
                    "message": "limit: 0 is invalid"
                }
            }),
            Some(400),
        );
        assert_eq!(validation.error_type, Some("invalid_request_error"));
        assert_eq!(validation.error_code, None);

        for msg in [
            "Rate limit reached, limit: 05 requests",
            "Rate limit reached, limit: 0.5 req/s",
        ] {
            let non_zero = capture_diag(
                &json!({
                    "error": {
                        "type": "rate_limit_error",
                        "code": "rate_limit_exceeded",
                        "message": msg
                    }
                }),
                Some(429),
            );
            assert_eq!(non_zero.error_type, Some("rate_limit_error"), "msg={msg}");
            assert_eq!(
                non_zero.error_code,
                Some("rate_limit_exceeded"),
                "msg={msg}"
            );
        }
    }

    #[test]
    fn gemini_json_array_error_body_unwraps_and_classifies() {
        let zero_limit = capture_diag(
            &json!([{
                "error": {
                    "code": 429,
                    "status": "RESOURCE_EXHAUSTED",
                    "message": "Quota exceeded for metric: generate_content_free_tier_requests, limit: 0"
                }
            }]),
            Some(429),
        );
        assert_eq!(zero_limit.error_type, Some("insufficient_quota"));
        assert_eq!(zero_limit.error_code, Some("insufficient_quota"));
        assert!(zero_limit
            .message
            .as_deref()
            .is_some_and(|m| m.contains("limit: 0")));

        let billing = capture_diag(
            &json!([{
                "error": {
                    "code": 429,
                    "status": "RESOURCE_EXHAUSTED",
                    "message": "Please enable billing on your Google Cloud project."
                }
            }]),
            Some(429),
        );
        assert_eq!(billing.error_type, Some("billing_error"));
        assert_eq!(billing.error_code, Some("insufficient_quota"));

        let transient = capture_diag(
            &json!([{
                "error": {
                    "code": 429,
                    "status": "RESOURCE_EXHAUSTED",
                    "message": "Resource has been exhausted (requests per minute)."
                }
            }]),
            Some(429),
        );
        assert_eq!(transient.error_type, Some("rate_limit_error"));
        assert_eq!(transient.error_code, Some("rate_limit_exceeded"));
    }

    #[test]
    fn gemini_details_retry_delay_parses_seconds_fractional_ms_and_compound() {
        for (raw, expected) in [
            ("42s", 42u64),
            ("12.5s", 13u64),
            ("500ms", 1u64),
            ("1m30s", 90u64),
        ] {
            let diag = capture_diag(
                &json!([{
                    "error": {
                        "code": 429,
                        "status": "RESOURCE_EXHAUSTED",
                        "message": "Rate limit exceeded.",
                        "details": [
                            {
                                "@type": "type.googleapis.com/google.rpc.RetryInfo",
                                "retryDelay": raw
                            }
                        ]
                    }
                }]),
                Some(429),
            );
            assert_eq!(diag.retry_delay_secs, Some(expected), "retryDelay={raw}");
            let serialized = serde_json::to_value(&diag).unwrap();
            assert_eq!(serialized["retry_delay_secs"], expected);
        }
    }

    #[test]
    fn opencode_retry_after_ms_and_retry_after_extract_across_nested_shapes() {
        let diag = capture_diag(
            &json!({
                "error": {
                    "type": "rate_limit_error",
                    "message": "Rate limited by upstream",
                    "data": {
                        "errorName": "provider.rate-limit",
                        "status": 429,
                        "retryAfterMs": 4500u64
                    }
                }
            }),
            Some(429),
        );
        assert_eq!(diag.retry_after_ms, Some(4500));
        let serialized = serde_json::to_value(&diag).unwrap();
        assert_eq!(serialized["retry_after_ms"], 4500u64);

        let snake = capture_diag(
            &json!({
                "retry_after_ms": "1750",
                "error": {
                    "type": "rate_limit_error",
                    "message": "Too many requests"
                }
            }),
            Some(429),
        );
        assert_eq!(snake.retry_after_ms, Some(1750));

        let secs = capture_diag(
            &json!({
                "error": {
                    "type": "rate_limit_error",
                    "message": "Too many requests",
                    "metadata": {
                        "retry_after": 12.5
                    }
                }
            }),
            Some(429),
        );
        assert_eq!(secs.retry_after_ms, Some(12_500));
    }

    #[test]
    fn openrouter_metadata_headers_epoch_ms_reset_and_natural_language_429_fallback() {
        let openrouter = capture_diag(
            &json!({
                "error": {
                    "code": 429,
                    "message": "Rate limit exceeded: free-models-per-min.",
                    "metadata": {
                        "headers": {
                            "X-RateLimit-Limit": "20",
                            "X-RateLimit-Remaining": "0",
                            "X-RateLimit-Reset": "1766670060000",
                            "Retry-After": "18"
                        }
                    }
                }
            }),
            Some(429),
        );
        assert_eq!(openrouter.resets_at_unix, Some(1_766_670_060));
        assert_eq!(openrouter.retry_delay_secs, Some(18));

        // Singular `reset_at` in epoch milliseconds also converts to unix seconds.
        let singular_ms = capture_diag(
            &json!({
                "error": {
                    "type": "rate_limit_error",
                    "message": "Too many requests",
                    "reset_at": 1_766_671_234_567u64
                }
            }),
            Some(429),
        );
        assert_eq!(singular_ms.resets_at_unix, Some(1_766_671_234));

        // Natural-language fallback fires on 429 when structured fields are absent.
        let nl_retry_in = capture_diag(
            &json!({
                "error": {
                    "type": "rate_limit_error",
                    "message": "Quota temporarily busy. Please retry in 38.4s."
                }
            }),
            Some(429),
        );
        assert_eq!(nl_retry_in.retry_delay_secs, Some(39));

        let nl_try_again = capture_diag(
            &json!({
                "error": {
                    "type": "rate_limit_error",
                    "message": "Too many requests, try again in 5s."
                }
            }),
            Some(429),
        );
        assert_eq!(nl_try_again.retry_delay_secs, Some(5));

        // Natural-language fallback must NOT fire on non-429 validation errors.
        let non_429 = capture_diag(
            &json!({
                "error": {
                    "type": "invalid_request_error",
                    "message": "Bad prompt text containing try again in 5s."
                }
            }),
            Some(400),
        );
        assert_eq!(non_429.retry_delay_secs, None);
    }

    #[test]
    fn extract_unix_timestamp_rejects_small_relative_reset_and_routes_to_resets_in_seconds() {
        assert_eq!(extract_unix_timestamp(Some(&json!("15"))), None);
        assert_eq!(extract_unix_timestamp(Some(&json!(15u64))), None);
        assert_eq!(extract_unix_timestamp(Some(&json!(999_999_999u64))), None);
        assert_eq!(
            extract_unix_timestamp(Some(&json!(1_000_000_000u64))),
            Some(1_000_000_000)
        );
        assert_eq!(
            extract_unix_timestamp(Some(&json!("1766670060000"))),
            Some(1_766_670_060)
        );

        let relative_reset = capture_diag(
            &json!({
                "error": {
                    "code": 429,
                    "message": "Rate limit exceeded.",
                    "metadata": {
                        "headers": {
                            "X-RateLimit-Reset": "15"
                        }
                    }
                }
            }),
            Some(429),
        );
        assert_eq!(relative_reset.resets_at_unix, None);
        assert_eq!(relative_reset.resets_in_seconds, Some(15));
    }

    #[test]
    fn rfc3339_reset_parsing_diagnostic_message_cap_and_custom_secret_redaction() {
        // RFC-3339 reset timestamps in headers and error objects parse cleanly.
        let rfc_diag = capture_diag(
            &json!({
                "error": {
                    "type": "rate_limit_error",
                    "message": "Rate limited.",
                    "metadata": {
                        "headers": {
                            "anthropic-ratelimit-requests-reset": "2026-12-28T23:05:00Z"
                        }
                    }
                }
            }),
            Some(429),
        );
        assert_eq!(
            rfc_diag.resets_at_unix,
            Some(super::super::parse_rfc3339_unix("2026-12-28T23:05:00Z").unwrap() as u64)
        );

        let offset_diag = capture_diag(
            &json!({
                "error": {
                    "type": "rate_limit_error",
                    "message": "Rate limited.",
                    "resets_at": "2026-12-28T18:05:00-05:00"
                }
            }),
            Some(429),
        );
        assert_eq!(offset_diag.resets_at_unix, rfc_diag.resets_at_unix);

        // Oversized multi-byte UTF-8 message containing a custom gateway secret straddling the 4 KiB
        // truncation boundary must redact the secret BEFORE truncating cleanly at <= 4096 bytes.
        let custom_secret = "gw_custom_secret_9876543210";
        let long_msg = format!(
            "{} {} {}",
            "世".repeat(1355),
            custom_secret,
            "tail ".repeat(200)
        );
        assert!(long_msg.len() > MAX_DIAGNOSTIC_MESSAGE_BYTES);
        let mut capture = Capture::new(
            vec![
                Secret::new("bearer-token".into()),
                Secret::new(custom_secret.into()),
            ],
            false,
        );
        let body = serde_json::to_vec(&json!({
            "error": {
                "type": "authentication_error",
                "message": long_msg
            }
        }))
        .unwrap();
        assert!(capture.push(&body));
        let diag = capture.diagnostic_with_status(true, false, Some(401));
        assert!(diag.message_redacted);
        let rendered = diag.message.as_deref().expect("message present");
        assert!(rendered.len() <= MAX_DIAGNOSTIC_MESSAGE_BYTES);
        assert!(rendered.ends_with("... [truncated]"));
        assert!(rendered.contains("[REDACTED]"));
        assert!(!rendered.contains(custom_secret));
        assert!(!rendered.contains("gw_custom_secret"));

        // Zero-alloc PARAMETERS matching recognizes all fixed forms and rejects partial quotes.
        for form in [
            "Unsupported parameter: temperature",
            "Unsupported parameter: 'temperature'",
            "Unknown parameter: top_p.",
            "Unrecognized request argument supplied: 'cache_control'.",
            "reasoning is not supported on this model",
        ] {
            let d = capture_diag(&json!({"detail": form}), Some(400));
            assert!(d.unsupported_parameter.is_some(), "form={form}");
        }
        let unmatched_quote = capture_diag(
            &json!({"detail": "Unsupported parameter: 'temperature"}),
            Some(400),
        );
        assert_eq!(unmatched_quote.unsupported_parameter, None);
    }
}
